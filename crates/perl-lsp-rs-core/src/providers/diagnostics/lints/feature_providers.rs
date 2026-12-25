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

/// How far an import reaches.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// Until the end of the enclosing block, like a pragma.
    Block,
    /// The rest of the file: an exported function belongs to the package.
    File,
}

struct Supply {
    features: Vec<&'static str>,
    start: usize,
    end: usize,
}

/// The features that a file's modules and own subs supply, found on first use.
///
/// Most files give PL900 nothing to report, so the tree is walked only when a
/// construct is about to be flagged.
pub(super) struct FeatureProviders<'a> {
    root: &'a Node,
    source: &'a str,
    supplies: OnceCell<Vec<Supply>>,
}

impl<'a> FeatureProviders<'a> {
    pub(super) fn new(root: &'a Node, source: &'a str) -> Self {
        Self { root, source, supplies: OnceCell::new() }
    }

    /// Whether a module import or a sub of the file supplies `feature` at `offset`.
    pub(super) fn supplies(&self, feature: &str, offset: usize) -> bool {
        self.supplies
            .get_or_init(|| {
                let mut found = Vec::new();
                collect(self.root, self.source, self.root.location.end, &mut found);
                found
            })
            .iter()
            .any(|supply| {
                supply.start <= offset && offset < supply.end && supply.features.contains(&feature)
            })
    }
}

fn collect(node: &Node, source: &str, block_end: usize, found: &mut Vec<Supply>) {
    let block_end = match &node.kind {
        NodeKind::Block { .. } => node.location.end,
        _ => block_end,
    };
    match &node.kind {
        NodeKind::Use { module, args, .. } => {
            let text = source.get(node.location.start..node.location.end).unwrap_or_default();
            if let Some((features, reach)) = supplied_by_use(module, args, text)
                && !features.is_empty()
            {
                let end = if reach == Reach::Block { block_end } else { usize::MAX };
                found.push(Supply { features, start: node.location.end, end });
            }
        }
        // `sub try (&;@) { ... }`: the file calls its own function.
        NodeKind::Subroutine { name: Some(name), .. } => {
            let features = replaceable_keywords(std::slice::from_ref(&name.as_str()));
            if !features.is_empty() {
                found.push(Supply { features, start: 0, end: usize::MAX });
            }
        }
        _ => {}
    }
    node.for_each_child(|child| collect(child, source, block_end, found));
}

fn supplied_by_use(
    module: &str,
    args: &[String],
    text: &str,
) -> Option<(Vec<&'static str>, Reach)> {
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
        return Some((vec!["signatures"], Reach::Block));
    }
    Some((replaceable_keywords(&words), Reach::File))
}

/// What a module with a known `import` supplies, or `None` for other modules.
fn known_module(
    name: &str,
    version: Option<&str>,
    words: &[&str],
) -> Option<(Vec<&'static str>, Reach)> {
    let features = match name {
        // Plain exporters: `try` is a function in the importing package.
        "Try::Tiny"
        | "Try::Tiny::Retry"
        | "Try::Catch"
        | "Try::Lite"
        | "Try"
        | "Exception::Class::TryCatch" => {
            let imported = words.is_empty()
                || words.iter().any(|word| *word == "try" || word.starts_with(':'));
            return Some((if imported { vec!["try"] } else { vec![] }, Reach::File));
        }
        "Error" => {
            let imported = words.iter().any(|word| matches!(*word, "try" | ":try"));
            return Some((if imported { vec!["try"] } else { vec![] }, Reach::File));
        }
        "Perl6::Say" | "Say::Compat" => return Some((vec!["say"], Reach::File)),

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
        // Its `class` keyword also imports `signatures` for the class body.
        "Object::Pad" => vec!["class", "signatures"],
        "MooseX::Declare" => vec!["class", "try"],
        "Switch" if words.iter().any(|word| word.eq_ignore_ascii_case("perl6")) => vec!["switch"],
        "Syntax::Infix::Smartmatch" => vec![INFIX_SMARTMATCH],
        "builtin::compat" => vec![BUILTIN_COMPAT],
        "signatures" => vec!["signatures"],

        // Modules that import features or a whole bundle for their caller.
        "common::sense" => vec!["say", "state", "switch"],
        "experimentals" => ALL_FEATURES.to_vec(),
        "stable" => ALL_FEATURES.into_iter().filter(|name| words.contains(name)).collect(),
        "Catmandu::Sane" | "latest" => features_enabled_by_version(PerlVersion::new(5, 10)),
        "Moops" => {
            let mut features = features_enabled_by_version(PerlVersion::new(5, 14));
            features.push("class");
            features
        }
        "Modern::Perl" => modern_perl_features(version.or(words.first().copied())),
        "perl5i::1" | "perl5i::2" | "perl5i::latest" => {
            let mut features = features_enabled_by_version(PerlVersion::new(5, 10));
            features.push("try");
            features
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
    Some((features, Reach::Block))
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
            "use 5.018;\nuse Feature::Compat::Class;\nclass Point { }\n",
            "use 5.042;\nuse Syntax::Infix::Smartmatch;\nmy $r = $x ~~ $y;\n",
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
