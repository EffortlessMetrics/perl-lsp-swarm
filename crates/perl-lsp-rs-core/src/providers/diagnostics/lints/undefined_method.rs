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
//! - is itself loaded from elsewhere, so this file only reopens it;
//! - is passed to a call in a file that loads an unknown module, which may patch
//!   it (`monkey_patch 'Foo', ...`).
//!
//! String `eval`, `do FILE`, a computed `require`, a computed glob assignment and
//! direct symbol-table access can define a method in any package, so one of them
//! opens every class in the file.
//!
//! The receiver must be an exact class: a class name, or a scalar holding the
//! result of its constructor. `$self` is not one, because a base class may call a
//! method that only a subclass defines.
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
use perl_semantic_analyzer::receiver_facts::{
    ReceiverFactContext, ReceiverFactFreshness, ReceiverFallbackState,
    receiver_fact_for_method_call,
};
use perl_semantic_analyzer::symbol::is_universal_method;
use perl_semantic_analyzer::type_inference::TypeInferenceEngine;
use perl_semantic_facts::Confidence;

use super::super::internal_types::{Diagnostic, RelatedInformation};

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

#[derive(Default)]
struct ClassInfo {
    methods: HashSet<String>,
    parents: HashSet<String>,
    /// Whether this file declares the package, rather than only naming it.
    declared: bool,
    /// Whether something could add a method this file does not show.
    open: bool,
}

/// Everything the file says about its packages.
#[derive(Default)]
struct FileClasses {
    classes: HashMap<String, ClassInfo>,
    /// Every name in this file that could be a method: subs, generated
    /// accessors, imported functions, constants and names tested with `can`.
    names: HashSet<String>,
    /// Scalars assigned after their declaration, so a constructor call at the
    /// declaration does not fix their class.
    reassigned: HashSet<String>,
    /// Something in the file could define a method in any package.
    all_open: bool,
    /// Packages declared with `class`, whose keyword a loaded module may own.
    class_blocks: HashSet<String>,
    loads_unknown_module: bool,
    /// Class names and scalars passed to a call, where unknown code can add
    /// methods to them: `monkey_patch 'Foo', ...` or `apply_roles($object)`.
    passed_classes: HashSet<String>,
    passed_scalars: HashSet<String>,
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
            for name in std::mem::take(&mut file.passed_classes) {
                file.open(&name);
            }
            file.reassigned.extend(std::mem::take(&mut file.passed_scalars));
        }
        // `use Object::Pad; class Foo { ... }` gives Foo its methods although
        // the module is loaded in the surrounding package.
        if file.loads_unknown_module {
            for name in std::mem::take(&mut file.class_blocks) {
                file.open(&name);
            }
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
        self.names.insert(name.to_string());
        self.class(package).methods.insert(name.to_string());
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
            NodeKind::Subroutine { name: Some(name), declarator, .. }
                if !is_lexical_sub_declarator(declarator.as_deref()) =>
            {
                self.add_method(package, name);
            }
            NodeKind::Method { name, .. } => self.add_method(package, name),
            NodeKind::Use { module, args, .. } => self.visit_use(module, args, package),
            NodeKind::FunctionCall { name, args } => {
                self.visit_call(name, args, package);
                if name != "bless" {
                    self.visit_passed(args);
                }
            }
            NodeKind::MethodCall { method, args, .. } => {
                if method == "can" {
                    self.names.extend(args.iter().filter_map(literal_words).flatten());
                }
                self.visit_passed(args);
            }
            // `mock Foo => (...)` parses as an indirect call on `Foo`.
            NodeKind::IndirectCall { method, object, args } => {
                if method != "new" {
                    self.visit_passed(std::slice::from_ref(object));
                }
                self.visit_passed(args);
            }
            NodeKind::Assignment { lhs, rhs, .. } => {
                self.visit_assigned(lhs, package);
                if self.visit_isa(lhs, rhs, package) {
                    return;
                }
            }
            NodeKind::VariableDeclaration { variable, initializer: Some(rhs), .. } => {
                if self.visit_isa(variable, rhs, package) {
                    return;
                }
            }
            NodeKind::Foreach { variable, .. } => self.visit_assigned(variable, package),
            // Any other mention of `@ISA` may change it out of sight.
            NodeKind::Variable { name, .. } => {
                if let Some(target) = isa_target(name, package) {
                    let target = target.to_string();
                    self.open(&target);
                }
                // `$Foo::{name}` and `%Foo::` are the symbol table itself.
                self.all_open |= name.len() > 2 && name.ends_with("::");
            }
            NodeKind::String { value, .. } if value.contains("ISA") => self.all_open = true,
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
                if let Some(name) = args.first().and_then(scalar_name) {
                    self.reassigned.insert(name);
                }
            }
            "bootstrap" => self.open(package),
            _ if name.starts_with("XSLoader::") || name.starts_with("DynaLoader::") => {
                self.open(package);
            }
            _ => {}
        }
    }

    fn visit_passed(&mut self, args: &[Node]) {
        for arg in args {
            match &arg.kind {
                NodeKind::String { value, .. } => {
                    self.passed_classes.insert(unquote(value).to_string());
                }
                NodeKind::Identifier { name } => {
                    self.passed_classes.insert(name.clone());
                }
                NodeKind::ArrayLiteral { elements } => self.visit_passed(elements),
                _ => self.passed_scalars.extend(scalar_name(arg)),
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
                self.reassigned.insert(name.clone());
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

    /// Whether this file may only add to a class that a loaded module defines.
    /// A file that defines the constructor is taken to define the class.
    fn may_only_reopen(&self, package: &str) -> bool {
        self.loads_unknown_module && !self.defines_constructor(package, &mut HashSet::new())
    }

    fn defines_constructor(&self, package: &str, seen: &mut HashSet<String>) -> bool {
        seen.insert(package.to_string())
            && self.classes.get(package).is_some_and(|class| {
                class.methods.contains("new")
                    || class.parents.iter().any(|parent| self.defines_constructor(parent, seen))
            })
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
    /// Lazily materialized type environment: the deferred pass is expensive,
    /// and only receiver-fact fallbacks ever read it, so the accessor runs at
    /// most once per evaluation and only when a call site needs it (#19051
    /// review).
    type_environment: &'b (dyn Fn() -> Option<&'b TypeInferenceEngine> + 'b),
    may_exist_elsewhere: &'b (dyn Fn(&str, &str) -> bool + 'b),
}

/// Warn when a method call names a method that its receiver class provably lacks.
///
/// `may_exist_elsewhere` is asked about `(class, method)` pairs that this file
/// alone proves missing, and vetoes the warning by returning `true`.
pub fn check_undefined_methods<'a, 'b>(
    root: &'a Node,
    source: &'a str,
    type_environment: &'b (dyn Fn() -> Option<&'b TypeInferenceEngine> + 'b),
    may_exist_elsewhere: &'b (dyn Fn(&str, &str) -> bool + 'b),
    diagnostics: &mut Vec<Diagnostic>,
) {
    let file = FileClasses::collect(root);
    let mut state = WalkState {
        package: "main".to_string(),
        locals: HashMap::new(),
        file: &file,
        source,
        type_environment,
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
        NodeKind::VariableDeclaration { variable, initializer, .. } => {
            forget_scalar(variable, state);
            if let Some(init) = initializer {
                record_constructor(variable, init, state);
                visit(init, state, diagnostics);
            }
        }
        NodeKind::VariableListDeclaration { variables, initializer, .. } => {
            for variable in variables {
                forget_scalar(variable, state);
            }
            if let Some(init) = initializer {
                visit(init, state, diagnostics);
            }
        }
        NodeKind::Assignment { lhs, rhs, .. } => {
            record_constructor(lhs, rhs, state);
            visit(lhs, state, diagnostics);
            visit(rhs, state, diagnostics);
        }
        NodeKind::MethodCall { object, method, args } => {
            maybe_warn_undefined_method(node, object, method, state, diagnostics);
            visit(object, state, diagnostics);
            for arg in args {
                visit(arg, state, diagnostics);
            }
        }
        NodeKind::Block { .. } => {
            let package = state.package.clone();
            let checkpoint = state.locals.clone();
            for child in node.children() {
                visit(child, state, diagnostics);
            }
            state.locals = checkpoint;
            state.package = package;
        }
        _ => {
            for child in node.children() {
                visit(child, state, diagnostics);
            }
        }
    }
}

fn forget_scalar(variable: &Node, state: &mut WalkState<'_, '_>) {
    if let Some(name) = scalar_name(variable) {
        state.locals.remove(&name);
    }
}

fn record_constructor(lhs: &Node, rhs: &Node, state: &mut WalkState<'_, '_>) {
    let Some(variable) = scalar_name(lhs) else {
        return;
    };
    if let Some(package) = constructor_package(rhs) {
        state.locals.insert(variable, package);
    } else {
        state.locals.remove(&variable);
    }
}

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
    if !is_static_method_name(method) || state.file.may_define(method) {
        return;
    }
    // `request->data` calls the sub `request` when there is one.
    if let NodeKind::Identifier { name } = &object.kind
        && state.file.names.contains(name)
    {
        return;
    }
    // A scalar assigned again anywhere may hold another class by now.
    if scalar_name(object).is_some_and(|name| state.file.reassigned.contains(&name)) {
        return;
    }
    let Some(receiver) =
        infer_receiver_package(object, state).or_else(|| receiver_fact_package(call, state))
    else {
        return;
    };
    let receiver = receiver.trim_end_matches("::");
    if !state.file.is_closed(receiver, &mut HashSet::new())
        || state.file.may_only_reopen(receiver)
        || (state.may_exist_elsewhere)(receiver, method)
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

fn infer_receiver_package(object: &Node, state: &WalkState<'_, '_>) -> Option<String> {
    match &object.kind {
        NodeKind::Identifier { name } if !name.is_empty() => Some(name.clone()),
        NodeKind::String { value, .. } => {
            let normalized = unquote(value);
            (!normalized.is_empty()).then(|| normalized.to_string())
        }
        NodeKind::Variable { sigil, name } if sigil == "$" => state.locals.get(name).cloned(),
        _ => None,
    }
}

/// Completion-grade receiver inference through the type environment.
///
/// Accepted only at the same trust level completion requires (`workspace.rs`
/// `exact_receiver_fact_evidence`): High confidence, Fresh evidence, Exact
/// fallback, no dynamic boundary. Medium-confidence receivers (array index,
/// dynamic hash key) and union receivers stay silent — diagnostics must not
/// be braver than completion.
///
/// An invocant is typed by its enclosing package, which is only a lower bound:
/// a base class may call a method that just its subclasses define, and those can
/// live anywhere. It therefore never proves a method missing.
fn receiver_fact_package(call: &Node, state: &WalkState<'_, '_>) -> Option<String> {
    if let NodeKind::MethodCall { object, .. } = &call.kind
        && scalar_name(object).is_some_and(|name| matches!(name.as_str(), "self" | "this"))
    {
        return None;
    }
    let type_environment = (state.type_environment)()?;
    let fact = receiver_fact_for_method_call(
        call,
        ReceiverFactContext::new(Some(type_environment.environment())).with_source(state.source),
    );

    let exact = fact.confidence == Confidence::High
        && fact.freshness == ReceiverFactFreshness::Fresh
        && fact.fallback_state == ReceiverFallbackState::Exact
        && fact.dynamic_boundary.is_none()
        && fact.source_range.is_some()
        && !fact.is_union_receiver();

    if exact { fact.package.clone() } else { None }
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
