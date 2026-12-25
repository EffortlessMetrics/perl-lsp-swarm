//! Strict diagnostics on Perl that `perl -c` accepts, and the invalid
//! neighbours that must keep failing. Every snippet was checked against
//! perl 5.38: `accepts` snippets compile, `rejects` snippets do not.

use perl_semantic_analyzer::Parser;
use perl_semantic_analyzer::analysis::scope_analyzer::{IssueKind, ScopeAnalyzer, ScopeIssue};
use perl_semantic_analyzer::pragma_tracker::PragmaTracker;
use perl_tdd_support::must;

fn analyze(code: &str) -> Vec<ScopeIssue> {
    let code = format!("use strict; use warnings;\n{code}");
    let ast = must(Parser::new(&code).parse());
    let pragmas = PragmaTracker::build(&ast);
    ScopeAnalyzer::new().analyze(&ast, &code, &pragmas)
}

/// Names reported at Error severity by the strict checks.
fn strict_errors(code: &str) -> Vec<String> {
    analyze(code)
        .into_iter()
        .filter(|issue| {
            matches!(issue.kind, IssueKind::UndeclaredVariable | IssueKind::UnquotedBareword)
        })
        .map(|issue| issue.variable_name)
        .collect()
}

#[track_caller]
fn accepts(snippets: &[&str]) {
    for code in snippets {
        assert_eq!(strict_errors(code), Vec::<String>::new(), "valid Perl: {code}");
    }
}

#[track_caller]
fn rejects(snippets: &[(&str, &str)]) {
    for (code, name) in snippets {
        assert_eq!(strict_errors(code), [*name], "invalid Perl: {code}");
    }
}

#[test]
fn element_access_reads_the_builtin_container() {
    accepts(&[
        "my $x = $ENV{HOME};",
        "$SIG{INT} = 'IGNORE';",
        "local $SIG{ALRM} = sub { die };",
        "print $INC{'strict.pm'}, $INC[0];",
        "print join ',', @ENV{qw(HOME PATH)};",
    ]);
    rejects(&[("my $x = $ENVX{HOME};", "$ENVX")]);
}

#[test]
fn last_index_reads_the_array() {
    accepts(&["my @l = (1); print $#l;", "sub f { return $#_ }", "print $#INC;"]);
    rejects(&[("print $#missing;", "$#missing")]);

    let issues = analyze("my @l; print $#l;");
    assert!(issues.is_empty(), "$#l uses @l, and is -1 when empty: {issues:?}");
}

#[test]
fn elements_of_arrays_named_like_sort_variables_count_as_uses() {
    let issues = analyze("my @a = (1); my %b = (k => 1); print $a[0], $b{k};");
    assert!(issues.is_empty(), "@a and %b are used: {issues:?}");

    let issues = analyze("my @a = (1); print $b[0];");
    assert!(issues.iter().any(|i| i.kind == IssueKind::UnusedVariable && i.variable_name == "@a"));
}

#[test]
fn glob_slots_and_topic_method_names_resolve() {
    accepts(&[
        "my $g = \\*STDOUT; print *$g{PACKAGE};",
        "my $o = shift; my @v = map { $o->$_() } qw(a b);",
        "print $<, $>, $(, $);",
    ]);
}

#[test]
fn bareword_filehandles_are_legal_in_handle_positions() {
    accepts(&[
        "print STDERR 'hi';",
        "printf STDERR '%s', 1;",
        "print(STDERR 'hi');",
        "open(FH, '<', 'x') or die; print FH 'x'; close(FH);",
        "open(FH, '<', 'x') || die; close(FH) || die;",
        "open FH, '<x' or die; close FH;",
        "open(my $copy, '>&', STDERR) or die; close $copy;",
        "opendir(DIR, '.') or die; closedir DIR;",
        "flock(FH, 2); seek(FH, 0, 0); binmode(STDOUT, ':utf8'); eof(FH);",
        "pipe(R, W) or die;",
        "open(OUT, '>x') or die; while (<STDIN>) { print OUT; }",
        "open(OUT, '>x') || die; while (<STDIN>) { print OUT; }",
        "print STDOUT;",
        "open(my $f, q{>&}, STDERR); close $f;",
        "open(my $f, '>& ', STDERR); close $f;",
        "chdir(DIR) || die;",
        "chdir(DIR # why\n) || die;",
        "eof(FH) > 0 and die;",
        "open(FH, '<', 'x') ? 1 : 0;",
        "print 1 if -t STDIN;",
        "print 1 if -e 'x' && -f _;",
    ]);
    rejects(&[
        ("my $x = STDERR;", "STDERR"),
        // Only `print {*STDERR}` and `print {$fh}` are blocks Perl accepts.
        ("print {STDERR} 'hi';", "STDERR"),
        ("seek(1, 0, FOO);", "FOO"),
        ("open(my $f, '>', fiel); close $f;", "fiel"),
        ("chdir(wrong ? 1 : 0);", "wrong"),
        ("open(my $f, '<&', STDIN); close $f;", "STDIN"),
        ("my $x = ref(FOO);", "FOO"),
    ]);
}

#[test]
fn quoted_and_label_words_are_not_barewords() {
    accepts(&[
        "my %o = (-verbose => 1); print $o{-verbose};",
        "my $x = -verbose; print $x;",
        "sub f { goto done; done: return 1 }",
        "my $class = Foo::Bar::; print $class;",
    ]);
}

#[test]
fn implicit_topic_is_not_a_bareword() {
    accepts(&["for (1 .. 2) { s/a/b/; }", "for (1 .. 2) { tr/a/b/; y/a/b/; }"]);
}

#[test]
fn imported_constants_and_functions_resolve() {
    accepts(&[
        "use Fcntl qw(:flock); my $l = LOCK_EX; print $l;",
        "use Fcntl qw(:mode); my $l = S_IRUSR; print $l;",
        "use Fcntl; my $f = O_RDONLY; print $f;",
        "use POSIX qw(:sys_wait_h); my $f = WNOHANG; print $f;",
        "use POSIX; my $e = EINTR; print $e;",
        "use POSIX (); my $e = POSIX::EINTR; print $e;",
        "use Cwd; my $d = cwd; print $d;",
    ]);
    rejects(&[
        ("use Fcntl (); my $f = O_RDONLY; print $f;", "O_RDONLY"),
        ("use Fcntl qw(:flock); my $f = LOCK_EXX; print $f;", "LOCK_EXX"),
        ("use Cwd; my $d = cdw; print $d;", "cdw"),
        ("use Scalar::Util; my $f = blessed; print $f;", "blessed"),
        ("my $c = Foo::Bar; print $c;", "Foo::Bar"),
        ("package A; use POSIX; package B; my $e = EINTR; print $e;", "EINTR"),
    ]);
}

#[test]
fn imported_variables_are_declared() {
    accepts(&[
        "use Config; my $c = $Config{osname}; print $c, @Config{qw(a b)};",
        "use Config qw(%Config); print $Config{osname};",
        "use English qw(-no_match_vars); print $OS_ERROR, $PID, @ARG;",
        "use vars qw[$A1 @A2]; print $A1, @A2;",
        "use vars qw/\n  $A1\n/; print $A1;",
        "use vars '$A1', \"%A3\"; print $A1, %A3;",
        "BEGIN { use vars qw($A1); } print $A1;",
        "sub f { use Config; return 1 } print $Config{osname};",
    ]);
    rejects(&[
        ("print $Config{osname};", "$Config"),
        ("use Config (); print $Conf{osname};", "$Conf"),
        ("use vars qw($A1); print $A2;", "$A2"),
        ("use Config (); print $Config{osname};", "$Config"),
        ("use English qw(-no_match_vars); print $MATCH;", "$MATCH"),
        ("package P; use vars qw($A1); package main; print $A1;", "$A1"),
    ]);
}

/// A module with unknown exports makes later barewords in its package
/// unproven, and nothing else does.
#[test]
fn unknown_imports_silence_only_what_they_can_define() {
    // These modules are not installed, so perl cannot check the snippets.
    accepts(&[
        "use Unknown::Module; my $x = maybe_imported; print $x;",
        "use Unknown::Module qw(:all); my $x = maybe_imported; print $x;",
        "use Unknown::Module; my $x = Unknown::Module::VALUE; print $x;",
    ]);
    rejects(&[
        ("use Unknown::Module (); my $x = wrong; print $x;", "wrong"),
        ("use Unknown::Module qw(right); my $x = wrong; print $x;", "wrong"),
        ("my $x = wrong; print $x; use Unknown::Module;", "wrong"),
        ("my $x = Nope::bar; print $x; use Unknown::Module;", "Nope::bar"),
        ("use Unknown::Module; package Other; my $x = wrong; print $x;", "wrong"),
        ("use Moose; my $x = udnef; print $x;", "udnef"),
    ]);
    rejects(&[
        ("use 5.010; my $x = wrong; print $x;", "wrong"),
        ("use 5.006; my $x = Nope::bar; print $x;", "Nope::bar"),
        ("require 5.006; my $x = Nope::bar; print $x;", "Nope::bar"),
        ("sub f { require Carp } my $x = Nope::bar; print $x;", "Nope::bar"),
        ("use Test::More; my $x = undeff; print $x;", "undeff"),
    ]);
}

#[test]
fn test_more_plan_is_not_an_import_list() {
    accepts(&[
        "use Test::More tests => 1; ok(1); done_testing;",
        "use Test::More; $TODO = 'later'; done_testing;",
        "use Test::More tests => 1; TODO: { local our $TODO = 'x'; ok(0); }",
        "use Test::More; sub f { our $TODO; return $TODO; } f(); done_testing;",
        "BEGIN { require Carp; Carp->import; } my $x = croak; print $x;",
        "BEGIN { require Carp; import Carp; } my $x = croak; print $x;",
        "BEGIN { require Carp; import Carp qw(cluck); } my $x = cluck; print $x;",
        "BEGIN { require Fcntl; import Fcntl qw(SEEK_SET) } my $y = SEEK_SET; print $y;",
        "BEGIN { require Fcntl; import Fcntl } my $y = O_RDONLY; print $y;",
        "BEGIN { require Fcntl; import Fcntl # all; of it\n} my $y = O_RDONLY; print $y;",
        "BEGIN { require Fcntl; import Fcntl qw{SEEK_SET} if $^O; } my $y = SEEK_SET; print $y;",
        "BEGIN { require Fcntl; import Fcntl 'SEEK_SET', 'SEEK_END'; } my $y = SEEK_END; print $y;",
        "BEGIN { require File::Glob; import File::Glob qw(:glob); } print GLOB_TILDE;",
    ]);
    let issues = analyze("use Test::More tests => 1; { local our $TODO = 'x'; ok(0); }");
    assert!(issues.is_empty(), "`our $TODO` names the exported variable: {issues:?}");
    rejects(&[("use Test::More tests => scalar(@ARGV) + 1; my $x = wrong; print $x;", "wrong")]);
    rejects(&[("use Test::More tests => 1; done_tseting;", "done_tseting")]);
}

#[test]
fn our_alias_outlives_a_package_statement() {
    accepts(&[
        "package P; our %C; package main; local $C{a} = 1; print $C{a};",
        "package P; our ($x, @y) = (1); package main; print $x, @y;",
    ]);
    rejects(&[("{ package P; our $x = 1; } print $x;", "$x")]);

    // `$x` is `$B::x`, which has a value.
    let issues = analyze("package A; our $x; package B; our $x = 1; package A; print $x;");
    assert!(issues.is_empty(), "the latest `our` names the variable: {issues:?}");
}

#[test]
fn local_is_not_a_redeclaration() {
    accepts(&[
        "our $x = 1; local $x = 2; local $x = 3; print $x;",
        "our @a; local (@a) = (1); print @a;",
    ]);
}

#[test]
fn goto_labels_and_indirect_import_are_not_barewords() {
    accepts(&[
        "my $h; close($h) || goto FAIL if $h; FAIL: print 1;",
        "require Getopt::Std; import Getopt::Std;",
        // None of these `#` starts a comment.
        "print '#' || goto DONE; DONE: print 1;",
        "my @l; print $#l; close(FH) || goto FAIL; FAIL: print 1;",
        "my $u = 'x # y'; print $u; require Getopt::Std; import Getopt::Std;",
        "BEGIN { my $c = '#'; print $c; require Carp; import Carp; } my $x = croak; print $x;",
    ]);
    rejects(&[
        ("my $x = $::import . wrong; print $x;", "wrong"),
        ("BEGIN { require Carp; import Carp qw(carp); } my $x = croak; print $x;", "croak"),
        ("BEGIN { require POSIX; import POSIX qw(floor); } my $x = wrong; print $x;", "wrong"),
        ("my $x = 1; # where to goto\nwrong; print $x;", "wrong"),
        ("my $x = 1; # TODO: fix import\nwrong if $x;", "wrong"),
    ]);
}

#[test]
fn compound_assignment_declares_its_target() {
    accepts(&["our $V ||= 0; print $V;", "my $x .= 'a'; print $x;"]);
    rejects(&[("my $x .= $y; print $x;", "$y")]);
}

#[test]
fn package_statement_ends_with_its_block() {
    accepts(&[
        "our $V = 1; sub f { package DB; return 1 } print $V;",
        "our $V = 1; { package Q; print 1; } print $V;",
        "our $V = 1; BEGIN { package Q; } print $V;",
    ]);
}

#[test]
fn localizing_an_element_declares_nothing() {
    let issues = analyze("local $ENV{A} = 1; local $ENV{B}; local $SIG{ALRM} = sub { 1 };");
    assert!(issues.is_empty(), "elements of builtin hashes: {issues:?}");
    let issues =
        analyze("our %h; local $h{a} = 1; local $h{b} = 2; my $r = {}; local $r->{c} = 1;");
    assert!(issues.is_empty(), "elements of declared hashes: {issues:?}");
    rejects(&[("local $h{a} = 1;", "$h")]);
}

#[test]
fn undef_placeholders_declare_nothing() {
    let issues = analyze("sub f { my (undef, undef, $x) = @_; return $x }");
    assert!(issues.is_empty(), "{issues:?}");
}

/// #19641: a bareword call to a sub that is already declared.
#[test]
fn declared_subs_can_be_called_as_barewords() {
    accepts(&[
        "sub myConst () {0.1234}\nmy $value = myConst; print $value;",
        "sub later; my $x = later; print $x;",
        "{ sub inner { 1 } } my $x = inner; print $x;",
        "BEGIN { *DEBUG = sub () { 0 }; } print 1 if DEBUG;",
        "sub ::root () { 1 } my $x = root; print $x;",
        "sub k () { 1 } { package Other; } my $x = k; print $x;",
        "use subs qw(k); my $x = k; print $x;",
        "sub A::K () { 1 } my $x = A::K; print $x;",
        "use feature 'state'; my sub foo { 1 } my $x = foo; print $x;",
        "use feature 'state'; state sub foo { 1 } my $x = foo; print $x;",
        "my sub foo { 1 } sub user { return foo }",
        "package A; our sub foo { 1 } package B; my $x = foo; print $x;",
        "{ our sub foo { 1 } } my $x = foo; print $x;",
    ]);
}

#[test]
fn undeclared_and_out_of_scope_subs_are_still_barewords() {
    rejects(&[
        ("my $x = nowhere; print $x;", "nowhere"),
        ("my $x = late; print $x; sub late { 1 }", "late"),
        ("sub rec { my $x = rec; return $x }", "rec"),
        ("package Other; sub k { 1 } package main; my $x = k; print $x;", "k"),
        ("{ package Other; sub k () { 1 } } my $x = k; print $x;", "k"),
        ("{ my sub foo { 1 } } my $x = foo; print $x;", "foo"),
        ("use feature 'state'; { state sub foo { 1 } } my $x = foo; print $x;", "foo"),
        ("sub f { my sub foo { 1 } return 1 } my $x = foo; print $x;", "foo"),
        ("*DEBUG = sub () { 0 }; print 1 if DEBUG;", "DEBUG"),
    ]);
}

fn unresolved_calls(code: &str) -> Vec<String> {
    analyze(code)
        .into_iter()
        .filter(|issue| issue.kind == IssueKind::UnresolvedQualifiedCall)
        .map(|issue| issue.variable_name)
        .collect()
}

// These calls run only if the sub exists by then, so what matters is whether
// anything besides the `sub`s in the file can add it.
#[test]
fn qualified_calls_into_packages_with_unseen_subs_are_not_judged() {
    for code in [
        // Imports, whatever their position.
        "use Test::More; package Other; main::is(1, 1, 'one'); package main; done_testing();",
        "{ package Other; sub t { main::is(1, 1) } } use Test::More; done_testing();",
        "{ package Foo; use Carp qw(croak); sub f { 1 } } eval { Foo::croak('x') }; print 1;",
        "{ package Foo; use Unknown::Module; sub f { 1 } } print Foo::g();",
        "{ package Foo; sub f { 1 } require Carp; Carp->import('croak'); } Foo::croak('x');",
        "{ package Foo; use constant K => 1; sub f { 1 } } print Foo::K();",
        // The package's own module, loaded next to an addition to it.
        "use Cwd (); { package Cwd; sub extra { 1 } } print Cwd::getcwd();",
        "{ package Cwd; sub extra { 1 } } require Cwd; print Cwd::getcwd();",
        // Subs made at run time.
        "{ package Foo; our $AUTOLOAD; sub AUTOLOAD { 1 } } print Foo::anything();",
        "{ package Foo; sub f { 1 } *g = \\&f; } print Foo::g();",
        "{ package Foo; sub f { 1 } } *Foo::g = sub { 1 }; print Foo::g();",
        "{ package Foo; sub f { 1 } } { no strict 'refs'; *{'Foo::g'} = sub { 1 }; } print Foo::g();",
        "{ package Foo; sub f { 1 } } eval 'sub Foo::g { 1 }'; print Foo::g();",
        "{ package Foo; sub f { 1 } } my $file = shift; do $file if $file; print Foo::g() if $file;",
        "{ package Foo; sub f { 1 } sub load { require 'foo_extra.pl' } } print 1; sub g { Foo::g() }",
        "{ package Foo; require XSLoader; sub f { 1 } sub l { XSLoader::load('Foo') } } sub g { Foo::g() } print 1;",
        "{ package Foo; sub f { 1 } } for my $n ('Foo::g') { no strict 'refs'; *$n = sub { 1 } } print Foo::g();",
        // The program that loads this file supplies `main`.
        "package Foo; sub usage { main::HELP() } 1;",
        // The code asks first.
        "{ package Foo; sub f { 1 } } print Foo::g() if defined &Foo::g;",
    ] {
        assert_eq!(unresolved_calls(code), Vec::<String>::new(), "{code}");
    }
}

#[test]
fn misspelled_qualified_calls_into_whole_packages_are_reported() {
    for (code, name) in [
        ("package Foo; sub bar { 1 } package main; print Foo::baz();", "Foo::baz"),
        (
            "{ package Foo; sub bar { 1 } } sub main_sub { 1 } print main::man_sub();",
            "main::man_sub",
        ),
        // Known imports, in this package or another, do not hide a typo.
        ("{ package Foo; use Carp; sub f { 1 } } print Foo::crok('x');", "Foo::crok"),
        ("use Unknown::Module; { package Foo; sub f { 1 } } print Foo::g();", "Foo::g"),
        ("{ package Foo; use Unknown::Module (); sub f { 1 } } print Foo::g();", "Foo::g"),
        (
            "{ package Foo; sub f { eval { 1 }; do { 1 }; require Carp; } } print Foo::g();",
            "Foo::g",
        ),
        (
            "{ package Foo; sub f { 1 } } { package Bar; sub AUTOLOAD { 1 } } print Foo::g();",
            "Foo::g",
        ),
        ("{ package Foo; sub f { 1 } } print Foo::g() if defined &Foo::f;", "Foo::g"),
    ] {
        assert_eq!(unresolved_calls(code), [name], "{code}");
    }
}

fn uninitialized(code: &str) -> Vec<String> {
    analyze(code)
        .into_iter()
        .filter(|issue| issue.kind == IssueKind::UninitializedVariable)
        .map(|issue| issue.variable_name)
        .collect()
}

// Perl runs each of these without a "Use of uninitialized value" warning.
#[test]
fn stores_that_perl_accepts_on_unset_variables_are_not_uninitialized_reads() {
    for code in [
        // Element updates create the element.
        "my %count; $count{lc $_}++ for qw(a b); print $count{a};",
        "my %n; --$n{x}; $n{y} += 1; $n{z} .= 'a'; $n{w} ||= 1; $n{v} //= 1; print $n{x};",
        "my @a; $a[0]++; print $a[0];",
        "my %h; push @{$h{x}}, 1; print $h{x}[0];",
        "my %h; push(@{$h{x}{y}}, 1); print $h{x}{y}[0];",
        "my %h; unshift @{$h{x}}, 1; print $h{x}->[0];",
        "my %h; $h{x}->[0]++; print $h{x}[0];",
        "my $r; $r->{x}++; print $r->{x};",
        "my $r; push @$r, 1; print $r->[0];",
        "my $n; $n++; print $n;",
        // A later pass of a loop sees what an earlier one stored.
        "my %seen; for (qw(a b a)) { next if $seen{$_}; $seen{$_} = 1; }",
        "my %seen; my @u = grep { !$seen{$_}++ } qw(a b a); print @u;",
        "my $last; for my $x (1, 2) { print $last if $last; $last = $x; }",
        // A sub runs after the file has set the variable.
        "my %h; sub get { return $h{x} } $h{x} = 1; print get();",
        "my $x; sub show { print $x } $x = 1; show();",
        "my $r; do { $r = shift @ARGV } while ($r); my $s; do { $s = 1 } until $s;",
        "my %h = (a => 1); for my ($k, $v) (%h) { print $k, $v }",
        "our $DEBUG; print 1 if $DEBUG;",
        // Filled in through a reference or an alias.
        "my %h; sub fill { $_[0]{x} = 1 } fill(\\%h); print $h{x};",
        "my $x; my $r = \\$x; $$r = 1; print $x;",
        "my $x; sub set { $_[0] = 1 } set($x); print $x;",
        "my $o = bless {}; my $x; sub put { $_[1] = 1 } $o->put($x); print $x;",
        "my $b; open(my $fh, '<', $0) or die; read($fh, $b, 3); print $b;",
        "my $fh; open($fh, '<', $0) or die; print scalar <$fh>;",
        "my $fh; open($fh, '<', $0) || die; print scalar <$fh>;",
        "my $d; opendir($d, '.') || die; print readdir $d;",
        "my ($r, $w); pipe($r, $w) || die; print $r, $w;",
        "my $b; open(my $fh, '<', $0) || die; sysread($fh, $b, 3) || die; print $b;",
        // Asking is not using.
        "my %h; print 'none' if !exists $h{x} && !defined $h{x}; delete $h{x};",
        "my $x; print 'unset' unless defined $x;",
    ] {
        assert_eq!(uninitialized(code), Vec::<String>::new(), "{code}");
    }
}

#[test]
fn reads_that_no_store_can_precede_are_still_reported() {
    for (code, name) in [
        ("my $x; print $x; $x = 1;", "$x"),
        ("my $x; do { print 1 } while ($x + 1 > 2);", "$x"),
        ("my $x; $x = 1 while $x + 1 < 2;", "$x"),
        ("my %h; print $h{x};", "$h"),
        ("my @items; print $items[0];", "$items"),
        ("my %h; my $k = 'x'; for (1) { print $h{$k}; }", "$h"),
        ("my %h; my $k; $h{$k}++;", "$k"),
        ("my %h; my $k; push @{$h{$k}}, 1;", "$k"),
        ("sub f { my $x; print $x; $x = 1; }", "$x"),
        ("for (1, 2) { my $x; print $x; $x = 1; }", "$x"),
        ("my $x; sub show { print $x } show();", "$x"),
    ] {
        assert_eq!(uninitialized(code), [name], "{code}");
    }
}

#[test]
fn elements_in_strings_count_as_uses_of_their_container() {
    for code in [
        "my %h = (x => 1); print \"$h{x}\\n\";",
        "my @a = (1); print \"first: $a[0]\\n\";",
        "my %h = (x => 1); print \"@h{'x'}\\n\";",
        "my %h = (x => [1]); print \"${h}{x} $h{x}[0]\\n\"; our $h;",
    ] {
        let unused: Vec<_> = analyze(code)
            .into_iter()
            .filter(|issue| issue.kind == IssueKind::UnusedVariable)
            .map(|issue| issue.variable_name)
            .collect();
        assert_eq!(unused, Vec::<String>::new(), "{code}");
    }
    let unused: Vec<_> = analyze("my %h = (x => 1); my $h = {}; print \"$h->{x}\\n\";")
        .into_iter()
        .filter(|issue| issue.kind == IssueKind::UnusedVariable)
        .map(|issue| issue.variable_name)
        .collect();
    assert_eq!(unused, ["%h"]);
}

#[test]
fn elements_that_are_called_read_their_container() {
    accepts(&[
        "my %opt = (m => 'main'); print $opt{m}->can('x');",
        "my %opt = (m => 'main'); my $can = 'can'; print 1 if $opt{m}->$can('x');",
        "my %h = (a => sub { 1 }); my $k = 'a'; print $h{$k}->(1);",
        "my @s = (sub { 1 }); print $s[0]->(1);",
        "my $c = 'main'; $c->${\\ (1 ? 'can' : 'isa')}('x'); my $m = $c->${\\ 'can'}('y');",
        "sub f { my %args = @_; return $args{package} || $args{class}->name } print 1;",
    ]);
    rejects(&[
        ("my $opt = {}; print $opt{m}->can('x');", "$opt"),
        ("my $h = {}; print $h{k}->(1);", "$h"),
    ]);
}

#[test]
fn declarations_that_a_call_or_list_assignment_fills_in_are_set() {
    for code in [
        "sub fill { ${$_[0]} = 1 } fill(\\my $out); print $out;",
        "sub push_to { push @{$_[0]}, 1 } push_to(\\my @lines); print $lines[0];",
        "sub set { $_[0] = $_[1] } set my $x => 5; print $x;",
        "my $a1; ($a1, my $b1) = (1, 2); print $a1, $b1;",
        "my $z; ($z, my @r) = (1, 2); print $z, $r[0];",
    ] {
        assert_eq!(uninitialized(code), Vec::<String>::new(), "{code}");
    }
    assert_eq!(uninitialized("my $r = \\my $x; my $y; print $y;"), ["$y"]);
}

#[test]
fn a_condition_declares_for_its_own_statement_only() {
    let redeclared = |code: &str| {
        analyze(code).iter().any(|issue| issue.kind == IssueKind::VariableRedeclaration)
    };
    for code in [
        "if (my $x = 1) { print $x } if (my $x = 2) { print $x }",
        "if (my $x = 0) { print $x } elsif (my $y = 1) { print $x, $y } else { print $x, $y }",
        "unless (my $x = 1) { print $x } unless (my $x = 2) { print $x }",
        "my %h; while (my ($k, $v) = each %h) { print $k, $v } while (my ($k, $v) = each %h) { print $k, $v }",
        "until (my $x = 1) { print $x } until (my $x = 1) { print $x }",
        "if ('ab' =~ /(.)/) { print 1 } print $1;",
    ] {
        accepts(&[code]);
        assert!(!redeclared(code), "{code}");
        assert!(
            analyze(code).iter().all(|i| i.kind != IssueKind::CaptureVarWithoutRegexMatch),
            "{code}"
        );
    }
    assert!(redeclared("my $x = 1; my $x = 2; print $x;"));
    rejects(&[("if (my $x = 1) { print $x } print $x;", "$x")]);
}

#[test]
fn constants_classes_and_current_sub_are_not_barewords() {
    accepts(&[
        "package Cn; use constant X => 1; package main; my $x = Cn::X; print $x;",
        "package Cn; use constant { X => 1, Y => 2 }; package main; print Cn::X + Cn::Y;",
        "use constant X => 1; my $x = main::X; print $x;",
        "use feature 'isa'; no warnings; my $o = bless {}; print 1 if $o isa Foo;",
        "use feature 'isa'; no warnings; my $o = bless {}; print 1 if $o isa Foo::Bar;",
        "use feature 'current_sub'; my $f = sub { my $n = shift; __SUB__->($n - 1) if $n }; $f->(2);",
        "use Fcntl; my $x = O_RDWR | O_CREAT; print $x;",
        "use Fcntl qw(:DEFAULT :flock); my $x = O_RDWR | LOCK_EX; print $x;",
    ]);
    rejects(&[
        ("package Cn; use constant X => 1; package main; my $x = Cn::Y; print $x;", "Cn::Y"),
        ("package Cn; use constant { X => 'Z' }; package main; my $x = Cn::Z; print $x;", "Cn::Z"),
        ("use Fcntl; my $x = LOCK_EX; print $x;", "LOCK_EX"),
    ]);
}
