//! Calls without parentheses must not be reported as syntax errors (#19905).
//!
//! #13489 made a token left over on the same line an error. These calls used to
//! leave their arguments over, so valid Perl was blamed for a parser gap.
//! `perl -c` accepts every valid source here once the subs it calls exist, and
//! rejects every invalid one.

mod cpan_test_helpers;

use cpan_test_helpers::{assert_clean_parse, parse};
use perl_parser_core::{Node, NodeKind, Parser};
use perl_tdd_support::must_some_with;

/// Stricter than `assert_no_blocking_diagnostics`: an editor shows an inferred
/// semicolon too, so no diagnostic of any kind may remain.
fn assert_silent(source: &str) {
    assert_clean_parse(source);
    let output = Parser::new(source).parse_with_recovery();
    assert!(
        output.diagnostics.is_empty(),
        "expected no diagnostics:\n{source}\n{:#?}",
        output.diagnostics
    );
}

fn assert_reported(source: &str) {
    let output = Parser::new(source).parse_with_recovery();
    assert!(
        output.diagnostics.iter().any(|error| error.blocks_clean_parse()),
        "expected a syntax error:\n{source}\n{}",
        output.ast.to_sexp()
    );
}

/// The arguments of the first call to `name`, in source order.
fn call_args<'a>(node: &'a Node, name: &str) -> Option<&'a [Node]> {
    if let NodeKind::FunctionCall { name: called, args } = &node.kind
        && called == name
    {
        return Some(args);
    }
    node.children().into_iter().find_map(|child| call_args(child, name))
}

/// Source text of each argument, so a test can tell which tokens the call owns.
fn arg_texts(source: &str, name: &str) -> Vec<String> {
    let ast = parse(source);
    let args = must_some_with(call_args(&ast, name), format!("no call to {name} in {source}"));
    args.iter().map(|arg| source[arg.location.start..arg.location.end].to_string()).collect()
}

#[test]
fn a_term_after_a_bareword_is_its_first_argument() {
    for (source, name, expected) in [
        ("ok !$x, 'name';", "ok", vec!["!$x", "'name'"]),
        ("ok !-e 'file', 'name';", "ok", vec!["!-e 'file'", "'name'"]),
        ("like last_build_log, qr/x/;", "like", vec!["last_build_log", "qr/x/"]),
        ("my $id = refaddr shift;", "refaddr", vec!["shift"]),
        ("my $name = refaddr shift->name;", "refaddr", vec!["shift->name"]),
        ("is_deeply curfile->list, [], 'x';", "is_deeply", vec!["curfile->list", "[]", "'x'"]),
        ("_open \\*STDIN, '<&=3';", "_open", vec!["\\*STDIN", "'<&=3'"]),
        ("apply sub { 1 }, 2;", "apply", vec!["sub { 1 }", "2"]),
        ("exit_code_is [], 1;", "exit_code_is", vec!["[]", "1"]),
        ("ok do { 1 }, 'x';", "ok", vec!["do { 1 }", "'x'"]),
        ("ok eval { 1 }, 'x';", "ok", vec!["eval { 1 }", "'x'"]),
        ("mock undef;", "mock", vec!["undef"]),
        ("mismatch qr/a/;", "mismatch", vec!["qr/a/"]),
        ("Test::More::is one() => 'un';", "Test::More::is", vec!["one()", "'un'"]),
        ("X __LINE__, 1;", "X", vec!["__LINE__", "1"]),
        ("my $t = gmtime shift->epoch;", "gmtime", vec!["shift->epoch"]),
        ("my @t = localtime time;", "localtime", vec!["time"]),
        ("my @t = localtime 0;", "localtime", vec!["0"]),
    ] {
        assert_silent(source);
        assert_eq!(arg_texts(source, name), expected, "arguments of {name} in {source}");
    }
}

#[test]
fn not_starts_an_argument() {
    assert_silent("is scalar keys %$h, 3;");
    for source in ["ok not($x), 'a';", "ok not $x;", "ok 1, not $x;"] {
        assert_silent(source);
    }
}

#[test]
fn a_block_call_on_the_next_line_is_an_argument() {
    let source = "like\n  exception { 1 },\n  qr/x/;";
    assert_silent(source);
    assert!(arg_texts(source, "like")[0].starts_with("exception { 1 }"));
}

#[test]
fn a_leading_double_colon_belongs_to_the_name() {
    for source in ["::is(1, 2);", "::is 1, 2;", "foo();\n::is(1, 2);"] {
        assert_silent(source);
        assert_eq!(arg_texts(source, "::is"), ["1", "2"], "{source}");
    }
}

#[test]
fn a_heredoc_after_a_bareword_keeps_its_body() {
    for source in [
        "croak <<EOM;\nif this { were code\nEOM\nprint 1;",
        "croak <<\"EOM\" . 'x', 2;\ntext\nEOM\n",
        "confess <<~'EOM';\n  text\n  EOM\n",
    ] {
        assert_silent(source);
        assert!(parse(source).to_sexp().contains("heredoc"), "{source}");
    }
}

/// The lexer reads `<<` after `$fh` as a shift inside parentheses.
#[test]
fn a_heredoc_printed_to_a_handle_inside_parentheses_keeps_its_body() {
    for source in [
        "subtest(a => sub {\n  print $fh <<EOM;\nif this { were code\nEOM\n  close $fh;\n});",
        "subtest(a => sub {\n  1 and print $fh <<'EOM';\ntext\nEOM\n});",
    ] {
        assert_silent(source);
        assert!(parse(source).to_sexp().contains("heredoc"), "{source}");
    }
    let shift = "f(sub { print $x << 2 });";
    assert_silent(shift);
    assert!(!parse(shift).to_sexp().contains("heredoc"));
}

#[test]
fn a_quoted_heredoc_label_may_begin_with_spaces() {
    assert_silent("warn <<\"    EOT\", <<B;\n  a\n    EOT\nb\nB\nprint 1;");
    assert_reported("warn <<\"    EOT\";\n  a\n  EOT\n");
}

#[test]
fn a_word_or_quote_after_an_output_handle_starts_the_list() {
    for source in [
        "print $fh substr($_, 0, 1);",
        "print $fh join(',', @items), \"\\n\";",
        "print $fh JSON::PP->new->encode($x);",
        "print $fh qq{done};",
        "printf $fh sprintf_format $x;",
        "$ok and print $fh uc $x;",
    ] {
        assert_silent(source);
    }
}

#[test]
fn an_operator_after_a_printed_variable_stays_with_it() {
    for source in [
        "print $1 . \" $2\\n\";",
        "print $x . 'a';",
        "print $x eq $y;",
        "print $x x 3;",
        "print $x isa Foo;",
        "print $x if $y;",
        "print $x << 2;",
    ] {
        assert_silent(source);
        assert!(!parse(source).to_sexp().contains("indirect_call"), "{source}");
    }
}

#[test]
fn an_uppercase_word_names_the_sort_comparator() {
    for source in ["sort ByName keys %h;", "sort ByName @names;", "sort ByName Names($t);"] {
        assert_silent(source);
        assert!(call_args(&parse(source), "sort").is_some(), "{source}");
    }
    for source in ["sort Foo->list;", "sort FOO, BAR;", "sort Foo::bar(1), 2;"] {
        assert_silent(source);
    }
}

#[test]
fn import_lists_after_a_class_are_arguments() {
    assert_silent("import Pod::Usage;");
    assert_silent("import File::Glob qw(:globally :nocase);");
}

/// Lists that begin with a prefix operator or a keyword.
#[test]
fn prefix_operators_start_an_output_list() {
    for (source, name, expected) in [
        ("print not $x;", "print", vec!["not $x"]),
        ("die not $x;", "die", vec!["not $x"]),
        ("foo ~$x, 1;", "foo", vec!["~$x", "1"]),
        ("my $t = gmtime 0 == 1;", "gmtime", vec!["0"]),
        ("my $t = localtime 5 ? 1 : 2;", "localtime", vec!["5"]),
    ] {
        assert_silent(source);
        assert_eq!(arg_texts(source, name), expected, "{source}");
    }
    for source in [
        "print $fh !$x;",
        "print $fh ~$x;",
        "print $fh not $x, 'y';",
        "print {$fh} not $x;",
        "my $r = (print $fh not $x) || 1;",
        "print $fh undef;",
        "print $fh do { 1 };",
        "print $fh sub { 1 };",
        "exec $x foo();",
        "import Foo qw(a);",
        "print $1 <<EOM;\nhi\nEOM\n",
    ] {
        assert_silent(source);
    }
}

/// Whitespace that begins a quoted label is not indentation, and the code after
/// the heredoc is still parsed.
#[test]
fn an_indented_heredoc_label_may_begin_with_spaces() {
    for source in [
        "print <<~\"  EOT\";\n    hi\n  EOT\nmy $after = 1;\n",
        "print <<~\"  EOT\";\n    hi\n    EOT\nmy $after = 1;\n",
        "print <<\"  EOT\";\n    hi\n  EOT\nmy $after = 1;\n",
    ] {
        assert_silent(source);
        assert!(parse(source).to_sexp().contains("after"), "{source}");
    }
}

/// Names that take no arguments, and infix words, end the term as before.
#[test]
fn operators_after_a_bareword_stay_operators() {
    for source in [
        "my $d = foo =~ /C/;",
        "my $d = foo != 1;",
        "my $n = max << 1;",
        "ok foo eq 'x', 'y';",
        "ok foo || bar;",
        "my $x = foo ? 1 : 2;",
        "my $t = localtime . 'x';",
        "my $t = localtime eq $x;",
    ] {
        assert_silent(source);
    }
}

#[test]
fn real_residue_is_still_reported() {
    for source in [
        "1 2;",
        "my $x = 1 print 'hi';",
        "'s' ::ok;",
        "[1] ::ok;",
        "$x = 'a' qr/b/;",
        "$x $y;",
        "foo() bar();",
        "foo(1) 'x';",
        "ok !;",
        "ok ~;",
        "print $x !;",
        "print not;",
        "print 1 not $y;",
        "ok not;",
        "ok \\;",
        "eq !1;",
        "$fh join(',', 1);",
        "print $x\nprint 'hi';",
    ] {
        assert_reported(source);
    }
}
