//! PL103 on variables that a `use` line or another file declares (#19922).
//!
//! `perl -c` (5.38) accepts every snippet that expects no report and rejects
//! every other one, except where a test says that the module is not known. The
//! ones with `use unless` need the `unless` module, which 5.38 does not include.

use perl_lsp_rs_core::providers::diagnostics::DiagnosticsProvider;
use perl_parser_core::Parser;
use perl_tdd_support::{must, must_some};
use perl_workspace::workspace::workspace_index::WorkspaceIndex;
use std::path::Path;
use std::sync::Arc;

const LEVELS: &str = r#"package Levels;
use strict; use warnings;
use Exporter qw(import);
our ($LOW, $HIGH, @NAMES, %BY_NAME, $OTHER, $DEFAULT) = (1, 2);
our @EXPORT = qw($DEFAULT);
our @EXPORT_OK = qw($LOW $HIGH @NAMES %BY_NAME $OTHER);
our %EXPORT_TAGS = (levels => [qw($LOW $HIGH @NAMES %BY_NAME)], other => ['$OTHER']);
1;
"#;

/// Builds its tags at run time, so their members are not known.
const COMPUTED: &str = r#"package Computed;
use strict; use warnings;
use Exporter qw(import);
our $LOW = 1;
our @EXPORT_OK = qw($LOW);
our %EXPORT_TAGS = (levels => [grep { /LOW/ } @EXPORT_OK]);
1;
"#;

const IMG: &str = "package Img;\nuse strict; use warnings;\n\
                   use vars qw($evalWarning %allTables);\nour $lexical = 1;\n\
                   require './lib/Img/Writer.pl';\n\
                   package Img::Other;\nuse vars qw($other);\n\
                   package Img::Block { our $x = 1; use vars qw($inner); }\n\
                   sub scoped { package Img::Sub; 1 }\n{ package Img::Bare; }\n\
                   use vars qw($late);\n1;\n";

/// PL103 names in `code`, saved as `path` in a workspace with the modules above.
fn undeclared(path: &str, code: &str) -> Vec<String> {
    let index = WorkspaceIndex::new();
    let uri = |path: &str| format!("file:///p/{path}");
    for (path, text) in [
        ("lib/Levels.pm", LEVELS),
        ("lib/Computed.pm", COMPUTED),
        ("lib/Img.pm", IMG),
        (path, code),
    ] {
        must(index.index_initial_file(must(url::Url::parse(&uri(path))), text.to_string()));
    }

    let mut parser = Parser::new(code);
    let ast = Arc::new(must(parser.parse()));
    let diagnostics =
        must_some(index.with_semantic_queries_for_uri(&uri(path), |file_id, queries| {
            DiagnosticsProvider::new().get_diagnostics_with_path_and_semantics(
                &ast,
                parser.errors(),
                code,
                None,
                &[],
                Some(Path::new(path)),
                file_id,
                &queries,
            )
        }));
    names(diagnostics)
}

fn names(diagnostics: Vec<perl_lsp_rs_core::providers::diagnostics::Diagnostic>) -> Vec<String> {
    diagnostics
        .into_iter()
        .filter(|diagnostic| diagnostic.code.as_deref() == Some("PL103"))
        .map(|diagnostic| must_some(diagnostic.message.split('\'').nth(1).map(str::to_string)))
        .collect()
}

fn in_script(body: &str) -> Vec<String> {
    undeclared("bin/run.pl", &format!("use strict; use warnings;\n{body}\n"))
}

#[test]
fn variables_of_an_imported_tag_are_declared() {
    for body in [
        "use Levels ':levels';\nprint $LOW, $HIGH;",
        "use Levels qw{ :levels };\nprint @NAMES, $NAMES[0], $#NAMES, %BY_NAME, $BY_NAME{a};",
        "use Levels qw(:levels $OTHER);\nprint \"$LOW $NAMES[0] $OTHER\";",
        "use Levels qw(:levels :other);\nprint $LOW + $OTHER;",
        "use Levels;\nprint $DEFAULT;",
        "use Levels qw(:DEFAULT $LOW);\nprint $DEFAULT, $LOW;",
        "BEGIN { require Levels; Levels->import(':levels') }\nprint $LOW;",
        "BEGIN { require Levels; Levels->import('$OTHER', qw($LOW)) }\nprint $LOW, $OTHER;",
        "use if $] > 5, Levels => ':levels';\nprint $LOW;",
        "use if ($] > 5), Levels => ':levels';\nprint $LOW;",
        "use if ($] > 5) && 1, 'Levels', ':levels';\nprint $LOW;",
        "use if ($] > 5, Levels => ':levels');\nprint $LOW;",
        "use if $] > 5, (Levels => ':levels');\nprint $LOW;",
        "use if $] > 5, # Newer\n  Levels => # tags\n  ':levels';\nprint $LOW;",
        "use unless $] < 5, Levels => ':levels';\nprint $LOW;",
        "use unless $] < 5, Levels => qw($LOW);\nprint $LOW;",
        "use Levels ':levels';\nprint %$LOW{a}, %$LOW[0], @$LOW{a}, $$LOW[0], $LOW->{a};",
    ] {
        assert_eq!(in_script(body), [""; 0], "{body}");
    }
}

#[test]
fn variables_that_a_known_module_does_not_import_are_reported() {
    for (body, name) in [
        // Misspelled, and exported only by a tag that is not imported.
        ("use Levels ':levels';\nprint $LOWW;", "$LOWW"),
        ("use Levels ':levels';\nprint $OTHER;", "$OTHER"),
        ("use Levels ':levels';\nprint $DEFAULT;", "$DEFAULT"),
        // `@NAMES` and `%BY_NAME` are exported, but these scalars are not.
        ("use Levels ':levels';\nprint $NAMES;", "$NAMES"),
        ("use Levels ':levels';\nprint $LOW{a};", "$LOW"),
        ("use Levels;\nprint $LOW;", "$LOW"),
        ("use Levels ();\nprint $DEFAULT;", "$DEFAULT"),
        // Before the import, and in another package.
        ("print $LOW;\nuse Levels ':levels';", "$LOW"),
        ("use Levels ':levels';\npackage Foo;\nprint $LOW;", "$LOW"),
        ("{ package Foo; use Levels ':levels'; print $LOW }\nprint $LOW;", "$LOW"),
        ("BEGIN { require Levels; Levels->import('$LOW') }\nprint $LOW, $OTHER;", "$OTHER"),
        ("package Foo { use Levels ':levels'; print $LOW }\nprint $LOW;", "$LOW"),
        ("Levels->import(':levels');\nprint $LOW;", "$LOW"),
    ] {
        assert_eq!(in_script(body), [name], "{body}");
    }
}

#[test]
fn unknown_tag_members_are_not_reported() {
    for body in [
        "use Computed ':levels';\nprint $LOW;",
        "use Levels ':no_such_tag';\nprint $LOW;",
        "use Not::Indexed ':all';\nprint $LOW;",
        "use Not::Indexed -target => 'Foo';\nprint $CLASS;",
        "use Not::Indexed 'Some::Class';\nprint $CLASS;",
        "use Not::Indexed qw(/^LOW/);\nprint $LOW;",
        "my @list; BEGIN { @list = ('$LOW') }\nuse Computed @list;\nprint $LOW;",
        "use if 1, 'Not::Indexed' => ':all';\nprint $LOW;",
        "my $m; BEGIN { $m = 'Levels' }\nuse if 1, $m => ':levels';\nprint $LOW;",
        "use vars map { \"\\$$_\" } qw(LOW);\nprint $LOW;",
        "use Not::Indexed title => 'Hello World', ':all';\nprint $LOW;",
        "use if (1, 'Not::Indexed' => 'Some::Class');\nprint $CLASS;",
    ] {
        assert_eq!(in_script(body), [""; 0], "{body}");
    }
}

#[test]
fn a_misspelled_variable_is_reported_when_no_import_can_declare_it() {
    for body in [
        "print $LOWW;",
        "use Not::Indexed;\nprint $LOWW;",
        "use Not::Indexed qw(low $HIGH);\nprint $LOWW;",
        "use Fcntl ':flock';\nuse POSIX qw(:sys_wait_h floor);\nprint $LOWW;",
        "use Getopt::Long qw(:config no_ignore_case);\nprint $LOWW;",
        "use Test::More tests => 1;\nprint $LOWW;",
        "use Data::Dumper qw(!Dumper);\nprint $LOWW;",
        "use Not::Indexed '!low';\nprint $LOWW;",
        "use Not::Indexed { getters => {} };\nprint $LOWW;",
        "use Not::Indexed (new => 1, rw => [qw(a)]);\nprint $LOWW;",
        "use Sub::Exporter -setup => { exports => ['x'] };\nprint $LOWW;",
        "use if $] > 5, 'Not::Indexed';\nprint $LOWW;",
        "use if $] > 5, feature => ':5.10';\nprint $LOWW;",
        "use if ($] > 5), feature => ':5.10';\nprint $LOWW;",
        "use if $^O eq 'MSWin32', feature => ':5.10';\nprint $LOWW;",
        "use if $] > 5, 'Levels' => ':levels';\nprint $LOWW;",
        "use if index('a', 'b') < 0, 'Fcntl', ':flock';\nprint $LOWW;",
        "use Not::Indexed title => 'Hello World';\nprint $LOWW;",
        "use Not::Indexed ('File', '/tmp/x.log');\nprint $LOWW;",
        "use Not::Indexed appname => 'My::App';\nprint $LOWW;",
        "use Not::Indexed (appname => 'My::App', debug => $ENV{DEBUG});\nprint $LOWW;",
    ] {
        assert_eq!(in_script(body), ["$LOWW"], "{body}");
    }
}

#[test]
fn a_certain_undeclared_bareword_is_still_reported() {
    let code = "use strict; use warnings;\nuse Fcntl ':flock';\nmy $x = LOCK_EXX;\n";
    let mut parser = Parser::new(code);
    let ast = Arc::new(must(parser.parse()));
    let barewords = DiagnosticsProvider::new()
        .get_diagnostics_with_path(&ast, parser.errors(), code, None, &[], None)
        .into_iter()
        .filter(|diagnostic| diagnostic.code.as_deref() == Some("PL109"))
        .count();
    assert_eq!(barewords, 1);
}

#[test]
fn use_vars_holds_in_every_file_of_the_package() {
    let writer = |body: &str| {
        undeclared("lib/Img/Writer.pl", &format!("package Img;\nuse strict;\n{body}\n1;\n"))
    };
    assert_eq!(writer("undef $evalWarning; print $allTables{x};"), [""; 0]);
    assert_eq!(writer("print $$evalWarning{x}, $$evalWarning[0], @$evalWarning;"), [""; 0]);
    // `our` in `Img.pm` ends with that file, and `$allTables` is not a hash.
    assert_eq!(writer("print $lexical, $allTables;"), ["$lexical", "$allTables"]);
    assert_eq!(in_script("print $evalWarning;"), ["$evalWarning"]);
    // `use vars` belongs to the package that contains it.
    assert_eq!(in_script("package Img::Other;\nprint $other;"), [""; 0]);
    assert_eq!(in_script("package Img::Other;\nprint $evalWarning;"), ["$evalWarning"]);
    assert_eq!(in_script("package Img;\nprint $other;"), ["$other"]);
    // A package that ends with its block does not own a later `use vars`.
    assert_eq!(in_script("package Img::Block;\nprint $inner;"), [""; 0]);
    assert_eq!(in_script("package Img::Other;\nprint $late;"), [""; 0]);
    for package in ["Img::Block", "Img::Sub", "Img::Bare"] {
        assert_eq!(in_script(&format!("package {package};\nprint $late;")), ["$late"]);
    }
    // Other packages of the same file.
    assert_eq!(in_script("package A; use vars qw($av);\npackage B; print $av;"), ["$av"]);
}

#[test]
fn without_a_workspace_a_tag_is_unknown() {
    let undeclared = |code: &str| {
        let mut parser = Parser::new(code);
        let ast = Arc::new(must(parser.parse()));
        names(DiagnosticsProvider::new().get_diagnostics_with_path(
            &ast,
            parser.errors(),
            code,
            None,
            &[],
            None,
        ))
    };
    assert_eq!(undeclared("use strict;\nuse Levels ':levels';\nprint $LOW;\n"), [""; 0]);
    assert_eq!(undeclared("use strict;\nuse Levels;\nprint $LOW;\n"), ["$LOW"]);
}
