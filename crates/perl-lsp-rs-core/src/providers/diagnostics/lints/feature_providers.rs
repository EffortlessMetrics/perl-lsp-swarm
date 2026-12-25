//! Modules that supply a version-gated keyword or enable a language feature.
//!
//! `PragmaTracker` reads the pragmas a file spells out (`use feature`,
//! `use VERSION`). It does not know that `use Try::Tiny;` exports `try`, or that
//! `use Mojo::Base -signatures;` calls `experimental->import('signatures')` for
//! its caller. The version lint (PL900) asks this module before it reports, so
//! that code which a loaded module makes valid is not flagged.
//!
//! The table records what each module's `import` does. A module that is not
//! listed counts only when the file itself names the keyword in the import list
//! (`use Foo qw(try)`) or passes the conventional `-signatures` flag. A project's
//! own setup module that enables features without saying so is not recognised.

use std::cell::OnceCell;

use perl_parser_core::ast::{Node, NodeKind};
use perl_pragma::{PerlVersion, features_enabled_by_version, parse_perl_version};

/// Name used for `~~` supplied by `Syntax::Infix::Smartmatch`. It replaces the
/// core operator, so unlike a feature bundle it also ends the deprecation.
pub(super) const INFIX_SMARTMATCH: &str = "Syntax::Infix::Smartmatch";

/// Name used for `builtin::` functions supplied by `builtin::compat`.
pub(super) const BUILTIN_COMPAT: &str = "builtin::compat";

/// Keywords that an ordinary function or keyword plugin can replace.
const REPLACEABLE_KEYWORDS: [&str; 4] = ["say", "try", "defer", "class"];

/// Everything PL900 checks, for modules that enable all features.
const ALL_FEATURES: [&str; 9] =
    ["say", "state", "switch", "signatures", "isa", "class", "defer", "try", "postderef"];

/// Pragmas and core modules whose arguments never import a keyword.
///
/// `feature` and `experimental` belong to `PragmaTracker`; PL900 also checks
/// that the declared version supports what they name.
const NOT_EXPORTERS: [&str; 16] = [
    "base",
    "builtin",
    "constant",
    "experimental",
    "feature",
    "fields",
    "if",
    "lib",
    "no",
    "overload",
    "parent",
    "strict",
    "subs",
    "utf8",
    "vars",
    "warnings",
];

/// The `class` keyword of Object::Pad also enables signatures, unless the file
/// asks for version 0.821 or later.
const CLASS_SIGNATURES: &str = "Object::Pad class";

/// Moops loads Try::Tiny into each class it declares.
const CLASS_TRY: &str = "Moops class";

/// What one `use` statement supplies.
#[derive(Default)]
struct Imports {
    /// Until the end of the enclosing block, like a pragma.
    block: Vec<&'static str>,
    /// Functions exported into the current package.
    package: Vec<&'static str>,
}

impl Imports {
    fn block(features: Vec<&'static str>) -> Self {
        Self { block: features, package: Vec::new() }
    }

    fn package(features: Vec<&'static str>) -> Self {
        Self { block: Vec::new(), package: features }
    }
}

struct Supply {
    features: Vec<&'static str>,
    start: usize,
    end: usize,
    /// The only package this reaches, for an exported function or an own sub.
    package: Option<String>,
}

struct PackageRegion {
    name: String,
    start: usize,
    end: usize,
}

#[derive(Default)]
struct Found {
    supplies: Vec<Supply>,
    packages: Vec<PackageRegion>,
}

impl Found {
    /// The package at `offset`: the latest declaration whose region covers it.
    fn package_at(&self, offset: usize) -> &str {
        self.packages
            .iter()
            .filter(|region| region.start <= offset && offset < region.end)
            .max_by_key(|region| region.start)
            .map_or("main", |region| region.name.as_str())
    }

    fn supplies(&self, feature: &str, offset: usize) -> bool {
        self.supplies.iter().any(|supply| {
            supply.start <= offset
                && offset < supply.end
                && supply.features.contains(&feature)
                && supply
                    .package
                    .as_deref()
                    .is_none_or(|package| package == self.package_at(offset))
        })
    }

    fn add(
        &mut self,
        features: Vec<&'static str>,
        start: usize,
        end: usize,
        package: Option<String>,
    ) {
        if !features.is_empty() {
            self.supplies.push(Supply { features, start, end, package });
        }
    }
}

/// The features that a file's modules and own subs supply, found on first use.
///
/// Most files give PL900 nothing to report, so the tree is walked only when a
/// construct is about to be flagged.
pub(in super::super) struct FeatureProviders<'a> {
    root: &'a Node,
    source: &'a str,
    found: OnceCell<Found>,
}

impl<'a> FeatureProviders<'a> {
    pub(in super::super) fn new(root: &'a Node, source: &'a str) -> Self {
        Self { root, source, found: OnceCell::new() }
    }

    /// Whether a module import or a sub of the file supplies `feature` at `offset`.
    pub(in super::super) fn supplies(&self, feature: &str, offset: usize) -> bool {
        self.found
            .get_or_init(|| {
                let mut found = Found::default();
                collect(self.root, self.source, usize::MAX, &mut found);
                found
            })
            .supplies(feature, offset)
    }
}

fn collect(node: &Node, source: &str, block_end: usize, found: &mut Found) {
    let block_end = match &node.kind {
        NodeKind::Block { .. } => node.location.end,
        _ => block_end,
    };
    let start = node.location.start;
    match &node.kind {
        NodeKind::Package { name, block, .. } => {
            let end = if block.is_some() { node.location.end } else { block_end };
            found.packages.push(PackageRegion { name: name.clone(), start, end });
        }
        NodeKind::Class { name, body, .. } => {
            // The `class` keyword itself is still in the enclosing package.
            let end = node.location.end;
            let body = body.location.start;
            found.packages.push(PackageRegion { name: name.clone(), start: body, end });
            if found.supplies(CLASS_SIGNATURES, start) {
                // The keyword imports the pragma before it opens the body, so it
                // outlasts the class.
                found.add(vec!["signatures"], start, block_end, None);
            }
            if found.supplies(CLASS_TRY, start) {
                found.add(vec!["try"], start, end, Some(name.clone()));
            }
        }
        // The parser has no `class Name;` form and leaves an error in its place.
        // It is the only sign that a class may last to the end of the block.
        NodeKind::Error { .. } if found.supplies(CLASS_SIGNATURES, start) => {
            found.add(vec!["signatures"], start, block_end, None);
        }
        NodeKind::Use { module, args, .. } => {
            let text = source.get(start..node.location.end).unwrap_or_default();
            if let Some(imports) = supplied_by_use(module, args, text) {
                let package = found.package_at(start).to_string();
                found.add(imports.block, node.location.end, block_end, None);
                found.add(imports.package, node.location.end, usize::MAX, Some(package));
            }
        }
        // `sub try (&;@) { ... }`: the package calls its own function.
        NodeKind::Subroutine { name: Some(name), .. } => {
            let package = found.package_at(start).to_string();
            found.add(replaceable_keywords(&[name.as_str()]), 0, usize::MAX, Some(package));
        }
        _ => {}
    }
    node.for_each_child(|child| collect(child, source, block_end, found));
}

fn supplied_by_use(module: &str, args: &[String], text: &str) -> Option<Imports> {
    // `use Module ();` never calls `import`. The parser drops the empty list.
    let compact: String = text.chars().filter(|ch| !ch.is_whitespace()).collect();
    if compact.trim_end_matches(';').ends_with("()") {
        return None;
    }

    // The parser folds `use Module VERSION` into the module string.
    let mut parts = module.split_whitespace();
    let name = parts.next()?;
    let version = parts.next();
    let words: Vec<&str> = args.iter().flat_map(|arg| import_words(arg)).collect();

    if name == "if" {
        // `use if CONDITION, 'Module', LIST;` may load the module.
        return (0..words.len())
            .find_map(|index| known_module(words[index], None, words.get(index + 1..)?));
    }
    if let Some(known) = known_module(name, version, &words) {
        return Some(known);
    }
    if NOT_EXPORTERS.contains(&name) {
        return None;
    }
    if words.contains(&"-signatures") {
        return Some(Imports::block(vec!["signatures"]));
    }
    Some(Imports::package(replaceable_keywords(&words)))
}

/// What a module with a known `import` supplies, or `None` for other modules.
fn known_module(name: &str, version: Option<&str>, words: &[&str]) -> Option<Imports> {
    let features = match name {
        // Plain exporters: `try` is a function in the importing package.
        "Try::Tiny"
        | "Try::Tiny::Retry"
        | "Try::Tiny::ByClass"
        | "Try::Catch"
        | "Try::Lite"
        | "Try"
        | "Exception::Class::TryCatch" => {
            let imported = words.is_empty()
                || words.iter().any(|word| *word == "try" || word.starts_with(':'));
            return Some(Imports::package(if imported { vec!["try"] } else { vec![] }));
        }
        "Error" => {
            let imported = words.iter().any(|word| matches!(*word, "try" | ":try"));
            return Some(Imports::package(if imported { vec!["try"] } else { vec![] }));
        }
        "Perl6::Say" => return Some(Imports::package(vec!["say"])),
        // Enables the feature on Perl 5.10 and later.
        "Say::Compat" => vec!["say"],

        // Keyword plugins and source filters.
        "TryCatch"
        | "Syntax::Keyword::Try"
        | "Feature::Compat::Try"
        | "Syntax::Feature::Try"
        | "Nice::Try"
        | "Try::Harder" => vec!["try"],
        "syntax" if words.contains(&"try") => vec!["try"],
        "Syntax::Keyword::Defer" | "Feature::Compat::Defer" => vec!["defer"],
        "Feature::Compat::Class" => vec!["class"],
        "Object::Pad" if version.is_some_and(is_object_pad_without_signatures) => vec!["class"],
        "Object::Pad" => vec!["class", CLASS_SIGNATURES],
        "MooseX::Declare" => vec!["class", "try"],
        "Switch" if words.iter().any(|word| word.eq_ignore_ascii_case("perl6")) => vec!["switch"],
        "Syntax::Infix::Smartmatch" => vec![INFIX_SMARTMATCH],
        "builtin::compat" => vec![BUILTIN_COMPAT],
        "signatures" => vec!["signatures"],

        // Modules that import features or a whole bundle for their caller.
        "common::sense" => vec!["say", "state", "switch"],
        "experimentals" => ALL_FEATURES.to_vec(),
        "stable" => ALL_FEATURES.into_iter().filter(|name| words.contains(name)).collect(),
        // Imports the bundle of the Perl that runs it, which may be a recent one.
        "latest" => {
            let mut features = features_enabled_by_version(PerlVersion::new(5, 10));
            features.extend(features_enabled_by_version(PerlVersion::new(5, 40)));
            features
        }
        // Also exports the functions of Try::Tiny::ByClass.
        "Catmandu::Sane" => {
            return Some(Imports {
                block: features_enabled_by_version(PerlVersion::new(5, 10)),
                package: vec!["try"],
            });
        }
        "Moops" => {
            let mut features = features_enabled_by_version(PerlVersion::new(5, 14));
            features.extend(["class", CLASS_TRY]);
            features
        }
        "Modern::Perl" => modern_perl_features(version.or(words.first().copied())),
        "perl5i::1" | "perl5i::2" | "perl5i::latest" => {
            return Some(Imports {
                block: features_enabled_by_version(PerlVersion::new(5, 10)),
                package: vec!["try"],
            });
        }
        // `Mojo::Base::import` returns at once without a flag or parent class.
        "Mojo::Base" if words.is_empty() => vec![],
        "Mojo::Base" | "Mojolicious::Lite" | "ojo" => {
            let mut features = features_enabled_by_version(PerlVersion::new(5, 16));
            if name == "ojo" || words.contains(&"-signatures") {
                features.extend(["signatures", "postderef"]);
            }
            features
        }
        _ => return None,
    };
    Some(Imports::block(features))
}

/// Whether `use Object::Pad VERSION` asks for 0.821 or later, whose `class` no
/// longer enables signatures.
fn is_object_pad_without_signatures(version: &str) -> bool {
    version.replace('_', "").parse::<f64>().is_ok_and(|version| version >= 0.821)
}

/// The bundle that `use Modern::Perl 'YEAR'` imports.
fn modern_perl_features(date: Option<&str>) -> Vec<&'static str> {
    let year = date.and_then(|date| date.get(..4)).and_then(|year| year.parse::<u32>().ok());
    let minor = match year {
        Some(2009 | 2010) => 10,
        Some(2012) => 14,
        Some(2013) => 16,
        Some(2014) => 18,
        Some(2015) => 20,
        Some(2016 | 2017) => 24,
        Some(year @ 2018..) => 26 + (year.min(2025) - 2018) * 2,
        _ => 12,
    };
    let mut features = features_enabled_by_version(PerlVersion::new(5, minor));
    if minor >= 34 {
        features.push("signatures");
    }
    features
}

fn replaceable_keywords(words: &[&str]) -> Vec<&'static str> {
    REPLACEABLE_KEYWORDS.into_iter().filter(|keyword| words.contains(keyword)).collect()
}

/// The words of one import argument: a quoted string, a `qw` list or a bareword.
fn import_words(arg: &str) -> Vec<&str> {
    let arg = arg.trim();
    if let Some(list) = arg.strip_prefix("qw") {
        let list = list.trim_start();
        let mut inner = list.chars();
        if inner.next().is_some_and(|open| !open.is_alphanumeric() && open != '_') {
            inner.next_back();
            return inner.as_str().split_whitespace().collect();
        }
    }
    let word = arg.trim_matches(|ch| ch == '\'' || ch == '"');
    // `use Module v1.2 LIST` consumes the version before `import`.
    if word.is_empty() || (word.starts_with('v') && parse_perl_version(word).is_some()) {
        return Vec::new();
    }
    vec![word]
}

#[cfg(test)]
mod tests {
    use super::super::version_compat::check_version_compat;
    use perl_parser::Parser;
    use perl_test_must::must_with;

    fn messages(source: &str) -> Vec<String> {
        let ast = must_with(Parser::new(source).parse(), "the test source must parse");
        let mut diagnostics = Vec::new();
        check_version_compat(&ast, source, &mut diagnostics);
        diagnostics.into_iter().map(|diagnostic| diagnostic.message).collect()
    }

    /// Each program is valid because of the module it loads (#19943).
    #[test]
    fn constructs_that_a_module_supplies_are_clean() {
        for source in [
            // try
            "use 5.008004;\nuse Try::Tiny;\nmy $v = try { die 'x' } catch { 1 };\n",
            "use 5.008004;\nuse Try::Tiny 0.30;\ntry { f() } catch { 1 };\n",
            "use 5.008004;\nuse Try::Tiny qw(try catch);\ntry { f() } catch { 1 };\n",
            "use 5.010;\nBEGIN { require Foo; }\n{ use Try::Tiny; }\ntry { f() } catch { 1 };\n",
            "use 5.010;\nuse TryCatch;\ntry { f() } catch ($e) { g($e) }\n",
            "use 5.014;\nuse Syntax::Keyword::Try;\ntry { f() } catch ($e) { g($e) }\n",
            "use 5.014;\nuse Syntax::Keyword::Try qw(try :experimental);\ntry { f() } catch ($e) { }\n",
            "use 5.014;\nuse Feature::Compat::Try;\ntry { f() } catch ($e) { g($e) }\n",
            "use 5.010;\nuse Error qw(:try);\ntry { f() } catch { 1 };\n",
            "use 5.010;\nuse My::Utils qw(try catch);\ntry { f() } catch { 1 };\n",
            "use 5.010;\nuse My::Utils 'try', 'catch';\ntry { f() } catch { 1 };\n",
            "use 5.010;\nsub try (&;@) { $_[0]->() }\nsub catch (&;@) { @_ }\ntry { f() } catch { 1 };\n",
            // signatures
            "use Mojolicious::Lite -signatures;\nget '/' => sub ($c) { $c->render };\n",
            "use Mojo::Base 'Foo', -signatures;\nsub f ($self) { $self }\n",
            "use Mojo::Base qw(-base -signatures);\nsub f ($self) { $self }\n",
            "use 5.020;\nuse Mojo::Base -strict, -signatures;\nsub f ($x) { $x->@* }\n",
            "package Foo { use Mojo::Base -base, -signatures; sub f ($x) { $x } }\n",
            "use ojo;\nmy $app = a('/' => sub ($c) { $c->render });\n",
            "use My::Base -signatures;\nsub f ($x) { $x }\n",
            "use signatures;\nsub f ($x) { $x }\n",
            "use Modern::Perl '2023';\nsub f ($x) { $x }\n",
            "use Modern::Perl 2023;\nsub f ($x) { $x }\n",
            "use experimentals;\nsub f ($x) { $x }\n",
            "use stable qw(signatures);\nsub f ($x) { $x }\n",
            // say, state and the rest
            "use 5.008001;\nuse Perl6::Say;\nsay 'hello';\n",
            "use 5.008001;\nuse Say::Compat;\nsay 'hello';\n",
            "use 5.008001;\nuse if $] < 5.010, 'Perl6::Say';\nsay 'hello';\n",
            "use 5.008001;\nuse common::sense;\nstate $x = 1;\nsay $x;\n",
            "use 5.008001;\nuse Modern::Perl;\nstate $x = 1;\nsay $x;\n",
            "use 5.008001;\nuse Mojo::Base -strict;\nsay 'hello';\n",
            "use 5.014;\nuse Syntax::Keyword::Defer;\n{ defer { f() } g(); }\n",
            "use 5.018;\nuse Object::Pad;\nclass Point { sub f ($x) { $x } }\n",
            "use 5.018;\nuse Object::Pad;\nclass Point { }\nsub f ($x) { $x }\n",
            "use 5.018;\nuse Object::Pad 0.66;\nclass Point { sub f ($x) { $x } }\n",
            "use 5.018;\nuse Object::Pad 0.821;\nclass Point { method f ($x) { $x } }\n",
            "use 5.018;\nuse Object::Pad;\nclass Point;\nsub f ($x) { $x }\n",
            "use 5.010;\nuse Catmandu::Sane;\ntry { f() } catch { 1 };\n",
            "use 5.010;\nuse Moops;\nclass Foo { sub f { try { g() } catch { 1 }; } }\n",
            "use latest;\nsub f ($x) { $x }\n",
            "package Lg;\nuse 5.008001;\nsub say { print @_ }\nsay('x');\n",
            "use 5.008001;\npackage A1;\nuse Perl6::Say;\npackage B1;\npackage A1;\nsay 'x';\n",
            "use 5.018;\nuse Feature::Compat::Class;\nclass Point { }\n",
            "use 5.042;\nuse Syntax::Infix::Smartmatch;\nmy $r = $x ~~ $y;\n",
            "use 5.010;\nsub class { 1 }\nclass Point { }\n",
            "use 5.010;\nuse builtin::compat;\nmy $x = builtin::true();\n",
        ] {
            let found = messages(source);
            assert!(found.is_empty(), "a module makes this valid:\n{source}\ngot: {found:?}");
        }
    }

    /// Nothing in these programs enables the construct, so each still warns.
    #[test]
    fn constructs_that_nothing_enables_are_reported() {
        for (source, construct) in [
            ("use 5.010;\ntry { f() } catch ($e) { }\n", "try/catch"),
            ("use 5.010;\nuse Try::Tiny ();\ntry { f() } catch ($e) { }\n", "try/catch"),
            ("use 5.010;\nuse Try::Tiny qw(catch);\ntry { f() } catch ($e) { }\n", "try/catch"),
            ("use 5.010;\nuse Error;\ntry { f() } catch ($e) { }\n", "try/catch"),
            ("use 5.010;\nuse Mojo::Base -strict;\ntry { f() } catch ($e) { }\n", "try/catch"),
            ("use 5.010;\nuse feature 'try';\ntry { f() } catch ($e) { }\n", "try/catch"),
            ("use 5.010;\ntry { f() } catch ($e) { }\nuse TryCatch;\n", "try/catch"),
            ("use 5.010;\n{ use TryCatch; }\ntry { f() } catch ($e) { }\n", "try/catch"),
            ("sub f ($x) { $x }\n", "signatures"),
            ("use Mojo::Base -base;\nsub f ($x) { $x }\n", "signatures"),
            ("use Mojolicious::Lite;\nget '/' => sub ($c) { $c };\n", "signatures"),
            ("use Mojo::Base;\nuse Moo;\nsub f ($x) { $x }\n", "signatures"),
            ("{ use Mojo::Base -strict, -signatures; }\nsub f ($x) { $x }\n", "signatures"),
            ("sub f ($x) { $x }\nuse Mojo::Base -strict, -signatures;\n", "signatures"),
            ("use Modern::Perl '2015';\nsub f ($x) { $x }\n", "signatures"),
            ("use Try::Tiny;\nsub f ($x) { $x }\n", "signatures"),
            ("use 5.008001;\nsay 'hello';\n", "'say'"),
            ("use 5.008001;\nuse Perl6::Say ();\nsay 'hello';\n", "'say'"),
            ("use 5.008001;\nuse Mojo::Base;\nsay 'hello';\n", "'say'"),
            ("use 5.008001;\nuse Try::Tiny;\nsay 'hello';\n", "'say'"),
            ("use 5.008001;\npackage A1;\nuse Perl6::Say;\npackage B1;\nsay 'x';\n", "'say'"),
            ("use 5.008001;\npackage A1 { use Perl6::Say; }\nsay 'x';\n", "'say'"),
            ("use 5.008001;\npackage Lg;\nsub say { 1 }\npackage main;\nsay 'x';\n", "'say'"),
            (
                "use 5.010;\npackage A1;\nuse Try::Tiny;\npackage B1;\ntry { f() } catch { 1 };\n",
                "try/catch",
            ),
            ("use 5.010;\nuse Moops;\ntry { f() } catch ($e) { }\n", "try/catch"),
            ("use Object::Pad;\nsub f ($x) { $x }\n", "signatures"),
            ("use Object::Pad;\nsub f ($x) { $x }\nclass Point { }\n", "signatures"),
            ("use Object::Pad;\n{ class Point { } }\nsub f ($x) { $x }\n", "signatures"),
            ("use Object::Pad 0.821;\nclass Point { sub f ($x) { $x } }\n", "signatures"),
            ("use 5.008001;\nuse Perl6::Say;\nstate $x = 1;\n", "'state'"),
        ] {
            let found = messages(source);
            assert!(
                found.iter().any(|message| message.contains(construct)),
                "nothing enables {construct} in:\n{source}\ngot: {found:?}"
            );
        }
    }
}
