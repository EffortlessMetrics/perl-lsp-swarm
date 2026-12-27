#![deny(clippy::map_err_ignore)] // Cohort C0 activation (#12598): census-clean on all targets; new findings move the crate to C1.
use perl_lsp_perltidy::native::{FormatContext, FormatDisposition};
use perl_lsp_perltidy::{
    BracePlacement, ElsePlacement, FinalNewline, FormatConfig, KeywordSpacing, NativeFormatter,
    PerlFormatter, TextPosition, TextRange, TrailingComma,
};

#[test]
fn native_formatter_formats_simple_lexical_declarations() {
    let formatter = NativeFormatter::new();
    let source = "my $x=1;\nour @y;\nstate %z;\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my $x = 1;\nour @y;\nstate %z;\n");
    assert_eq!(result.edits.len(), 1);
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_formats_simple_lexical_declaration_lists() {
    let formatter = NativeFormatter::new();
    let source = "my($x,$y)=($a,$b);\nour($left,@right);\nstate($count,%seen)=seed();\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        "my ($x, $y) = ($a, $b);\nour ($left, @right);\nstate ($count, %seen) = seed();\n"
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_formats_simple_binary_expressions() {
    let formatter = NativeFormatter::new();
    let source = "my$x=$y+1;\nreturn$x*2;\nif($x==2){return$y+1;}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        "my $x = $y + 1;\nreturn $x * 2;\nif ($x == 2) {\n    return $y + 1;\n}\n"
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_formats_simple_assignments() {
    let formatter = NativeFormatter::new();
    let source = "$x=1;\n$y=$x+2;\nsub bump{$x=$x+1;return$x;}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        "$x = 1;\n$y = $x + 2;\nsub bump {\n    $x = $x + 1;\n    return $x;\n}\n"
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_formats_simple_call_expressions() {
    let formatter = NativeFormatter::new();
    let source = "my$x=foo($y,1);\n$z=bar();\nreturn baz($x,$z);\nfoo($x,bar());\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        "my $x = foo($y, 1);\n$z = bar();\nreturn baz($x, $z);\nfoo($x, bar());\n"
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_formats_simple_list_literals() {
    let formatter = NativeFormatter::new();
    let source = "my@xs=(1,2,$y);\n$x=(foo(1),bar($y));\nreturn($x,3);\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        "my @xs = (1, 2, $y);\n$x = (foo(1), bar($y));\nreturn ($x, 3);\n"
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_formats_simple_hash_constructors() {
    let formatter = NativeFormatter::new();
    let source = "my$h={foo=>1,bar=>$x};\n$x={nested=>{ok=>1},list=>(1,2)};\nreturn{answer=>42};\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        "my $h = {foo => 1, bar => $x};\n$x = {nested => {ok => 1}, list => (1, 2)};\nreturn {answer => 42};\n"
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_formats_simple_module_declarations() {
    let formatter = NativeFormatter::new();
    let source =
        "package Foo::Bar ;\nuse strict ;\nno warnings ;\nrequire Foo::Bar ;\nuse lib 'lib';\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        "package Foo::Bar;\nuse strict;\nno warnings;\nrequire Foo::Bar;\nuse lib 'lib';\n"
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_formats_simple_method_calls() {
    let formatter = NativeFormatter::new();
    let source = "$x=$obj->build();\n$z=$obj->empty();\nreturn $obj->wrap(foo(1),{ok=>1});\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        "$x = $obj->build();\n$z = $obj->empty();\nreturn $obj->wrap(foo(1), {ok => 1});\n"
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_formats_simple_method_call_chains() {
    let formatter = NativeFormatter::new();
    let source = "$x=$obj->build()->name();\nreturn $obj->find($id)->wrap(foo(1),{ok=>1});\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        "$x = $obj->build()->name();\nreturn $obj->find($id)->wrap(foo(1), {ok => 1});\n"
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_wraps_simple_calls_lists_and_hashes_by_line_width() {
    let formatter = NativeFormatter::new();
    let config = FormatConfig { line_width: 18, indent_width: 2, ..FormatConfig::default() };
    let source = concat!(
        "my$result=foo($alpha,$beta,$gamma);\n",
        "my@items=($alpha,$beta,$gamma);\n",
        "my$hash={alpha=>$alpha,beta=>$beta};\n",
        "return $object->wrap($alpha,$beta,$gamma);\n",
    );

    let result = formatter.format_document(source, &config);

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        concat!(
            "my $result = foo(\n",
            "  $alpha,\n",
            "  $beta,\n",
            "  $gamma\n",
            ");\n",
            "my @items = (\n",
            "  $alpha,\n",
            "  $beta,\n",
            "  $gamma\n",
            ");\n",
            "my $hash = {\n",
            "  alpha => $alpha,\n",
            "  beta => $beta\n",
            "};\n",
            "return $object->wrap(\n",
            "  $alpha,\n",
            "  $beta,\n",
            "  $gamma\n",
            ");\n",
        )
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_adds_trailing_commas_only_when_wrapped_and_configured() {
    let formatter = NativeFormatter::new();
    let config = FormatConfig {
        line_width: 18,
        indent_width: 2,
        trailing_comma: TrailingComma::AddWhenWrapped,
        ..FormatConfig::default()
    };
    let source = concat!(
        "my$result=foo($alpha,$beta,$gamma);\n",
        "my@items=($alpha,$beta,$gamma);\n",
        "my$hash={alpha=>$alpha,beta=>$beta};\n",
        "return foo($a,$b);\n",
    );

    let result = formatter.format_document(source, &config);

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        concat!(
            "my $result = foo(\n",
            "  $alpha,\n",
            "  $beta,\n",
            "  $gamma,\n",
            ");\n",
            "my @items = (\n",
            "  $alpha,\n",
            "  $beta,\n",
            "  $gamma,\n",
            ");\n",
            "my $hash = {\n",
            "  alpha => $alpha,\n",
            "  beta => $beta,\n",
            "};\n",
            "return foo($a, $b);\n",
        )
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_wraps_delimited_expression_when_statement_prefix_exceeds_width() {
    let formatter = NativeFormatter::new();
    let config = FormatConfig { line_width: 30, indent_width: 2, ..FormatConfig::default() };
    let source = "my$long_variable_name=foo($a,$b);\nreturn foo($a,$b);\n";

    let result = formatter.format_document(source, &config);

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        concat!(
            "my $long_variable_name = foo(\n",
            "  $a,\n",
            "  $b\n",
            ");\n",
            "return foo($a, $b);\n",
        )
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_preserves_indent_and_line_endings_for_simple_declarations() {
    let formatter = NativeFormatter::new();
    let source = "  my $x=1;\r\n\tour @y;\r\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert_eq!(result.formatted, "  my $x = 1;\r\n\tour @y;\r\n");
}

#[test]
fn native_formatter_is_idempotent_for_simple_lexical_layout() {
    let formatter = NativeFormatter::new();
    let source = "my $x=1;\n";

    let once = formatter.format_document(source, &FormatConfig::default());
    let twice = formatter.format_document(&once.formatted, &FormatConfig::default());

    assert_eq!(once.formatted, twice.formatted);
    assert!(!twice.changed);
}

#[test]
fn native_formatter_formats_print_statements() {
    // #17663: bare print statements are now formattable.
    let formatter = NativeFormatter::new();
    let source = "my $x=1;\nprint$x;\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert_eq!(result.formatted, "my $x = 1;\nprint $x;\n");
}

#[test]
fn native_formatter_preserves_trailing_comment_while_formatting_simple_statement() {
    let formatter = NativeFormatter::new();
    let source = "my$x=1; # keep this exact comment\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my $x = 1; # keep this exact comment\n");
}

#[test]
fn native_formatter_formats_simple_trailing_comment_matrix() {
    let formatter = NativeFormatter::new();
    let source = concat!(
        "# leading file comment\n",
        "my$x=1; # trailing assignment comment\n",
        "if($x){ # trailing block opener comment\n",
        "    return$x; # trailing return comment\n",
        "}\n",
    );

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        concat!(
            "# leading file comment\n",
            "my $x = 1; # trailing assignment comment\n",
            "if ($x) { # trailing block opener comment\n",
            "    return $x; # trailing return comment\n",
            "}\n",
        )
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_matches_the_comment_matrix_fixture() {
    // `cargo xtask native-format check` compares this pair byte for byte, but
    // no pull-request test runs it over the checked-in fixtures.
    let source = include_str!("fixtures/native_formatter/comment_preserve_matrix.pl");
    let expected = include_str!("fixtures/native_formatter/comment_preserve_matrix.expected.pl");

    let result = NativeFormatter::new().format_document(source, &FormatConfig::default());

    assert_eq!(result.formatted, expected);
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_preserves_trailing_comments_on_supported_blocks() {
    let formatter = NativeFormatter::new();
    let source = concat!(
        "sub demo{return 1;} # sub tail\n",
        "if($ok){return 1;} # if tail\n",
        "while($ok){next;} # while tail\n",
        "unless($ok){return 0;} # unless tail\n",
        "until($done){return 1;} # until tail\n",
        "foreach my$item(@items){return$item;} # foreach tail\n",
        "for(my$i=0;$i<3;$i++){next;} # for tail\n",
        "if($maybe){return 2;}else{return 3;} # if else tail\n",
        "while($again){next;}continue{last;} # continue tail\n",
    );

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        concat!(
            "sub demo {\n",
            "    return 1;\n",
            "} # sub tail\n",
            "if ($ok) {\n",
            "    return 1;\n",
            "} # if tail\n",
            "while ($ok) {\n",
            "    next;\n",
            "} # while tail\n",
            "unless ($ok) {\n",
            "    return 0;\n",
            "} # unless tail\n",
            "until ($done) {\n",
            "    return 1;\n",
            "} # until tail\n",
            "foreach my $item (@items) {\n",
            "    return $item;\n",
            "} # foreach tail\n",
            "for (my $i = 0; $i < 3; $i++) {\n",
            "    next;\n",
            "} # for tail\n",
            "if ($maybe) {\n",
            "    return 2;\n",
            "} else {\n",
            "    return 3;\n",
            "} # if else tail\n",
            "while ($again) {\n",
            "    next;\n",
            "} continue {\n",
            "    last;\n",
            "} # continue tail\n",
        )
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_does_not_treat_hash_inside_strings_as_trailing_comment() {
    let formatter = NativeFormatter::new();
    let source = "my$msg=\"#not a comment\";\nreturn\"#value\";\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my $msg = \"#not a comment\";\nreturn \"#value\";\n");
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_combines_simple_layout_with_final_newline_policy() {
    let formatter = NativeFormatter::new();
    let config = FormatConfig { final_newline: FinalNewline::Insert, ..FormatConfig::default() };

    let result = formatter.format_document("my $x=1;", &config);

    assert_eq!(result.formatted, "my $x = 1;\n");
}

#[test]
fn native_range_formatter_formats_only_selected_simple_declaration_line() {
    let formatter = NativeFormatter::new();
    let source = "my$x=1;\nmy$y=2;\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 7));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my$x=1;\nmy $y = 2;\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(
        result.edits[0].range,
        TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 7))
    );
    assert_eq!(result.edits[0].new_text, "my $y = 2;");
}

#[test]
fn native_range_formatter_preserves_trailing_comment_on_selected_simple_statement_line() {
    let formatter = NativeFormatter::new();
    let source = "my$x=1; # keep\nmy$y=2;\n";
    let range = TextRange::new(TextPosition::new(0, 0), TextPosition::new(0, 14));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my $x = 1; # keep\nmy$y=2;\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "my $x = 1; # keep");
}

#[test]
fn native_range_formatter_keeps_neighboring_leading_comment_outside_selected_line() {
    let formatter = NativeFormatter::new();
    let source = "# applies to next declaration\nmy$x=1;\nmy$y=2;\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 7));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "# applies to next declaration\nmy $x = 1;\nmy$y=2;\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "my $x = 1;");
}

#[test]
fn native_range_formatter_formats_selected_simple_lexical_declaration_list_line() {
    let formatter = NativeFormatter::new();
    let source = "my($x,$y)=($a,$b);\nmy$z=1;\n";
    let range = TextRange::new(TextPosition::new(0, 0), TextPosition::new(0, 18));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my ($x, $y) = ($a, $b);\nmy$z=1;\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "my ($x, $y) = ($a, $b);");
}

#[test]
fn native_range_formatter_formats_selected_simple_binary_expression_line() {
    let formatter = NativeFormatter::new();
    let source = "my$x=$y+1;\nreturn$x*2;\n";
    let range = TextRange::new(TextPosition::new(0, 0), TextPosition::new(0, 10));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my $x = $y + 1;\nreturn$x*2;\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "my $x = $y + 1;");
}

#[test]
fn native_range_formatter_formats_selected_simple_assignment_line() {
    let formatter = NativeFormatter::new();
    let source = "$x=1;\n$y=$x+2;\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 8));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "$x=1;\n$y = $x + 2;\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "$y = $x + 2;");
}

#[test]
fn native_range_formatter_formats_selected_simple_call_expression_line() {
    let formatter = NativeFormatter::new();
    let source = "my$x=foo($y,1);\nreturn baz($x,$y);\n";
    let range = TextRange::new(TextPosition::new(0, 0), TextPosition::new(0, 15));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my $x = foo($y, 1);\nreturn baz($x,$y);\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "my $x = foo($y, 1);");
}

#[test]
fn native_range_formatter_formats_selected_simple_list_literal_line() {
    let formatter = NativeFormatter::new();
    let source = "my@xs=(1,2,$y);\nreturn($x,3);\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 13));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my@xs=(1,2,$y);\nreturn ($x, 3);\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "return ($x, 3);");
}

#[test]
fn native_range_formatter_formats_selected_simple_hash_constructor_line() {
    let formatter = NativeFormatter::new();
    let source = "my$h={foo=>1,bar=>$x};\nreturn{answer=>42};\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 19));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my$h={foo=>1,bar=>$x};\nreturn {answer => 42};\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "return {answer => 42};");
}

#[test]
fn native_range_formatter_formats_selected_simple_module_declaration_line() {
    let formatter = NativeFormatter::new();
    let source = "package Foo::Bar ;\nuse strict ;\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 12));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "package Foo::Bar ;\nuse strict;\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "use strict;");
}

#[test]
fn native_range_formatter_formats_selected_simple_method_call_line() {
    let formatter = NativeFormatter::new();
    let source = "$x=$obj->empty();\nreturn $obj->build(1,$y);\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 25));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "$x=$obj->empty();\nreturn $obj->build(1, $y);\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "return $obj->build(1, $y);");
}

#[test]
fn native_range_formatter_formats_selected_simple_method_chain_line() {
    let formatter = NativeFormatter::new();
    let source = "$x=$obj->build()->name();\nreturn $obj->find($id)->wrap({ok=>1});\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 38));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        "$x=$obj->build()->name();\nreturn $obj->find($id)->wrap({ok => 1});\n"
    );
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "return $obj->find($id)->wrap({ok => 1});");
}

#[test]
fn native_range_formatter_wraps_selected_simple_call_line_by_width() {
    let formatter = NativeFormatter::new();
    let source = "$x=1;\nreturn $object->wrap($alpha,$beta,$gamma);\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 42));
    let config = FormatConfig { line_width: 18, indent_width: 2, ..FormatConfig::default() };

    let result = formatter.format_range(source, range, &config);

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        concat!(
            "$x=1;\n",
            "return $object->wrap(\n",
            "  $alpha,\n",
            "  $beta,\n",
            "  $gamma\n",
            ");\n",
        )
    );
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(
        result.edits[0].new_text,
        "return $object->wrap(\n  $alpha,\n  $beta,\n  $gamma\n);"
    );
}

#[test]
fn native_range_formatter_treats_end_line_at_character_zero_as_exclusive() {
    let formatter = NativeFormatter::new();
    let source = "my$x=1;\nmy$y=2;\n";
    let range = TextRange::new(TextPosition::new(0, 0), TextPosition::new(1, 0));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert_eq!(result.formatted, "my $x = 1;\nmy$y=2;\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].new_text, "my $x = 1;");
}

#[test]
fn native_formatter_formats_compact_keyword_variable_boundary_when_tokenized_safely() {
    let formatter = NativeFormatter::new();
    let source = "my$x=1;\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my $x = 1;\n");
}

#[test]
fn native_formatter_expands_simple_subroutine_blocks() {
    let formatter = NativeFormatter::new();
    let source = "sub answer{my$x=1;return$x;}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "sub answer {\n    my $x = 1;\n    return $x;\n}\n");
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_handles_consecutive_empty_statements() {
    let formatter = NativeFormatter::new();
    let sources = [
        ";\n",
        "print 1;;;\n",
        "if($ok){;}\n",
        "if($ok){;;}\n",
        "if($ok){print 1;;}\n",
        "if($ok){if($nested){;;}}\n",
        "sub answer{;;}\n",
        "sub answer{if($ok){;;}}\n",
        "while($ok){;;}continue{;;}\n",
        "for(;;){;;}\n",
        "for($i=0;;$i++){;;}\n",
        "foreach $x(@xs){;;}\n",
        "if($ok){print 1;}else{;;}\n",
    ];

    let assert_unchanged = |source: &str| {
        let result = formatter.format_document(source, &FormatConfig::default());
        assert_eq!(result.formatted, source, "unsupported input must remain unchanged: {source:?}");
        assert!(!result.changed, "unsupported input must not report changes: {source:?}");
        assert!(result.edits.is_empty(), "unsupported input must not emit edits: {source:?}");
        assert!(
            result.diagnostics.is_empty(),
            "valid unsupported input must stay diagnostic-free: {source:?}"
        );
    };

    for source in sources {
        assert_unchanged(source);
    }

    let bodies = [
        ";",
        ";;",
        ";;;",
        "print 1;;",
        ";print 1;",
        "if($nested){;;};",
        "if($nested){print 1;;};",
        "for(;;){;;};",
    ];
    for body in bodies {
        for source in [format!("sub answer{{{body}}}\n"), format!("if($ok){{{body}}}\n")] {
            assert_unchanged(&source);
        }
    }

    let valid_source = "if($ok){return 1;}\n";
    let result = formatter.format_document(valid_source, &FormatConfig::default());
    assert!(result.changed, "valid statements should still be formatted");
    assert_eq!(result.formatted, "if ($ok) {\n    return 1;\n}\n");
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_places_opening_braces_on_next_line_when_configured() {
    let formatter = NativeFormatter::new();
    let config =
        FormatConfig { brace_placement: BracePlacement::NextLine, ..FormatConfig::default() };
    let source = "sub answer{return 1;}\nif($ok){return 1;}else{return 0;}\nwhile($ok){next;}continue{last;}\n";

    let result = formatter.format_document(source, &config);

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        concat!(
            "sub answer\n",
            "{\n",
            "    return 1;\n",
            "}\n",
            "if ($ok)\n",
            "{\n",
            "    return 1;\n",
            "} else\n",
            "{\n",
            "    return 0;\n",
            "}\n",
            "while ($ok)\n",
            "{\n",
            "    next;\n",
            "} continue\n",
            "{\n",
            "    last;\n",
            "}\n",
        )
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_places_else_tails_on_separate_lines_when_configured() {
    let formatter = NativeFormatter::new();
    let config =
        FormatConfig { else_placement: ElsePlacement::SeparateLine, ..FormatConfig::default() };
    let source = "if($a){return 1;}elsif($b){return 2;}else{return 3;}\nunless($ok){return 0;}else{return 1;}\n";

    let result = formatter.format_document(source, &config);

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        concat!(
            "if ($a) {\n",
            "    return 1;\n",
            "}\n",
            "elsif ($b) {\n",
            "    return 2;\n",
            "}\n",
            "else {\n",
            "    return 3;\n",
            "}\n",
            "unless ($ok) {\n",
            "    return 0;\n",
            "}\n",
            "else {\n",
            "    return 1;\n",
            "}\n",
        )
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_compacts_keyword_condition_spacing_when_configured() {
    let formatter = NativeFormatter::new();
    let config =
        FormatConfig { keyword_spacing: KeywordSpacing::Compact, ..FormatConfig::default() };
    let source =
        "if($a){return 1;}elsif($b){return 2;}else{return 3;}\nwhile($ok){next;}continue{last;}\n";

    let result = formatter.format_document(source, &config);

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        concat!(
            "if($a) {\n",
            "    return 1;\n",
            "} elsif($b) {\n",
            "    return 2;\n",
            "} else {\n",
            "    return 3;\n",
            "}\n",
            "while($ok) {\n",
            "    next;\n",
            "} continue {\n",
            "    last;\n",
            "}\n",
        )
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_uses_configured_indent_for_simple_subroutine_blocks() {
    let formatter = NativeFormatter::new();
    let config = FormatConfig { indent_width: 2, ..FormatConfig::default() };
    let source = "sub answer{return 1;}\n";

    let result = formatter.format_document(source, &config);

    assert_eq!(result.formatted, "sub answer {\n  return 1;\n}\n");
}

#[test]
fn native_formatter_expands_simple_if_blocks() {
    let formatter = NativeFormatter::new();
    let source = "if($ok){my$x=1;return$x;}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "if ($ok) {\n    my $x = 1;\n    return $x;\n}\n");
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_uses_configured_indent_for_simple_if_blocks() {
    let formatter = NativeFormatter::new();
    let config = FormatConfig { indent_width: 2, ..FormatConfig::default() };
    let source = "  if($ok){return 1;}\n";

    let result = formatter.format_document(source, &config);

    assert_eq!(result.formatted, "  if ($ok) {\n    return 1;\n  }\n");
}

#[test]
fn native_formatter_expands_simple_while_blocks() {
    let formatter = NativeFormatter::new();
    let source = "while($ok){my$x=1;return$x;}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "while ($ok) {\n    my $x = 1;\n    return $x;\n}\n");
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_expands_simple_while_continue_blocks() {
    let formatter = NativeFormatter::new();
    let source = "while($ok){next;}continue{last;}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "while ($ok) {\n    next;\n} continue {\n    last;\n}\n");
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_uses_configured_indent_for_simple_while_blocks() {
    let formatter = NativeFormatter::new();
    let config = FormatConfig { indent_width: 2, ..FormatConfig::default() };
    let source = "  while($ok){return 1;}\n";

    let result = formatter.format_document(source, &config);

    assert_eq!(result.formatted, "  while ($ok) {\n    return 1;\n  }\n");
}

#[test]
fn native_formatter_expands_simple_unless_blocks() {
    let formatter = NativeFormatter::new();
    let source = "unless($ok){my$x=1;return$x;}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "unless ($ok) {\n    my $x = 1;\n    return $x;\n}\n");
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_expands_simple_until_blocks() {
    let formatter = NativeFormatter::new();
    let source = "until($done){return 1;}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "until ($done) {\n    return 1;\n}\n");
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_expands_simple_foreach_blocks() {
    let formatter = NativeFormatter::new();
    let source = "foreach my$item(@items){return$item;}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "foreach my $item (@items) {\n    return $item;\n}\n");
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_formats_simple_loop_control_statements() {
    let formatter = NativeFormatter::new();
    let source = "foreach my$item(@items){next;last LOOP;redo;}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        "foreach my $item (@items) {\n    next;\n    last LOOP;\n    redo;\n}\n"
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_expands_simple_foreach_continue_blocks() {
    let formatter = NativeFormatter::new();
    let source = "foreach my$item(@items){next;}continue{redo;}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        "foreach my $item (@items) {\n    next;\n} continue {\n    redo;\n}\n"
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_expands_simple_for_foreach_alias_blocks() {
    let formatter = NativeFormatter::new();
    let source = "for$item(@items){return$item;}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "for $item (@items) {\n    return $item;\n}\n");
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_expands_simple_c_style_for_blocks() {
    let formatter = NativeFormatter::new();
    let source = "for(my$i=0;$i<3;$i++){next;}\nfor(;$ok;--$remaining){last;}\nfor(;;){redo;}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        concat!(
            "for (my $i = 0; $i < 3; $i++) {\n",
            "    next;\n",
            "}\n",
            "for (; $ok; --$remaining) {\n",
            "    last;\n",
            "}\n",
            "for (;;) {\n",
            "    redo;\n",
            "}\n",
        )
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_rejects_invalid_c_style_for_continue_blocks() {
    let formatter = NativeFormatter::new();
    // Perl rejects a continue block after a C-style for loop (#16296).
    let source = "for(my$i=0;$i<3;$i++){next;}continue{tick($i);}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(!result.changed);
    assert_eq!(result.formatted, source);
    assert!(result.edits.is_empty());
    assert_eq!(result.diagnostics.len(), 1);
    assert_eq!(result.diagnostics[0].code, "native.format.parse_error");
}

#[test]
fn native_formatter_expands_simple_if_else_blocks() {
    let formatter = NativeFormatter::new();
    let source = "if($ok){return 1;}else{return 0;}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "if ($ok) {\n    return 1;\n} else {\n    return 0;\n}\n");
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_expands_simple_if_elsif_else_blocks() {
    let formatter = NativeFormatter::new();
    let source = "if($ok){return 1;}elsif($maybe){return 2;}else{return 0;}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        "if ($ok) {\n    return 1;\n} elsif ($maybe) {\n    return 2;\n} else {\n    return 0;\n}\n"
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_formatter_expands_simple_unless_else_blocks() {
    let formatter = NativeFormatter::new();
    let source = "unless($ok){return 0;}else{return 1;}\n";

    let result = formatter.format_document(source, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "unless ($ok) {\n    return 0;\n} else {\n    return 1;\n}\n");
    assert!(result.diagnostics.is_empty());
}

#[test]
fn native_range_formatter_formats_selected_simple_subroutine_line() {
    let formatter = NativeFormatter::new();
    let source = "my$x=1;\nsub answer{our@y;return@y;}\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 27));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my$x=1;\nsub answer {\n    our @y;\n    return @y;\n}\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "sub answer {\n    our @y;\n    return @y;\n}");
}

#[test]
fn native_range_formatter_formats_selected_simple_if_line() {
    let formatter = NativeFormatter::new();
    let source = "my$x=1;\nif($ok){return$x;}\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 18));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my$x=1;\nif ($ok) {\n    return $x;\n}\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "if ($ok) {\n    return $x;\n}");
}

#[test]
fn native_range_formatter_formats_selected_simple_while_line() {
    let formatter = NativeFormatter::new();
    let source = "my$x=1;\nwhile($ok){return$x;}\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 21));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my$x=1;\nwhile ($ok) {\n    return $x;\n}\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "while ($ok) {\n    return $x;\n}");
}

#[test]
fn native_range_formatter_formats_selected_simple_while_continue_line() {
    let formatter = NativeFormatter::new();
    let source = "my$x=1;\nwhile($ok){next;}continue{last;}\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 32));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my$x=1;\nwhile ($ok) {\n    next;\n} continue {\n    last;\n}\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "while ($ok) {\n    next;\n} continue {\n    last;\n}");
}

#[test]
fn native_range_formatter_formats_selected_simple_unless_line() {
    let formatter = NativeFormatter::new();
    let source = "my$x=1;\nunless($ok){return$x;}\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 22));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my$x=1;\nunless ($ok) {\n    return $x;\n}\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "unless ($ok) {\n    return $x;\n}");
}

#[test]
fn native_range_formatter_formats_selected_simple_foreach_line() {
    let formatter = NativeFormatter::new();
    let source = "my$x=1;\nforeach my$item(@items){return$item;}\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 37));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my$x=1;\nforeach my $item (@items) {\n    return $item;\n}\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "foreach my $item (@items) {\n    return $item;\n}");
}

#[test]
fn native_range_formatter_formats_selected_simple_loop_control_line() {
    let formatter = NativeFormatter::new();
    let source = "my$x=1;\nforeach my$item(@items){next;last LOOP;redo;}\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 45));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        "my$x=1;\nforeach my $item (@items) {\n    next;\n    last LOOP;\n    redo;\n}\n"
    );
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(
        result.edits[0].new_text,
        "foreach my $item (@items) {\n    next;\n    last LOOP;\n    redo;\n}"
    );
}

#[test]
fn native_range_formatter_formats_selected_simple_c_style_for_line() {
    let formatter = NativeFormatter::new();
    let source = "my$x=1;\nfor(my$i=0;$i<3;$i++){next;}\n";
    let range = TextRange {
        start: TextPosition { line: 1, character: 0 },
        end: TextPosition { line: 1, character: 28 },
    };

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(result.formatted, "my$x=1;\nfor (my $i = 0; $i < 3; $i++) {\n    next;\n}\n");
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].new_text, "for (my $i = 0; $i < 3; $i++) {\n    next;\n}");
}

#[test]
fn native_range_formatter_rejects_selected_invalid_c_style_for_continue_line() {
    let formatter = NativeFormatter::new();
    let source = "my$x=1;\nfor(my$i=0;$i<3;$i++){next;}continue{tick($i);}\n";
    let range = TextRange {
        start: TextPosition { line: 1, character: 0 },
        end: TextPosition { line: 1, character: 47 },
    };

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(!result.changed);
    assert_eq!(result.formatted, source);
    assert!(result.edits.is_empty());
    assert_eq!(result.diagnostics.len(), 1);
    assert_eq!(result.diagnostics[0].code, "native.format.parse_error");
}

#[test]
fn native_range_formatter_formats_selected_simple_if_else_line() {
    let formatter = NativeFormatter::new();
    let source = "my$x=1;\nif($ok){return 1;}else{return 0;}\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 33));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        "my$x=1;\nif ($ok) {\n    return 1;\n} else {\n    return 0;\n}\n"
    );
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(result.edits[0].new_text, "if ($ok) {\n    return 1;\n} else {\n    return 0;\n}");
}

#[test]
fn native_range_formatter_formats_selected_simple_if_elsif_else_line() {
    let formatter = NativeFormatter::new();
    let source = "my$x=1;\nif($ok){return 1;}elsif($maybe){return 2;}else{return 0;}\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(1, 57));

    let result = formatter.format_range(source, range, &FormatConfig::default());

    assert!(result.changed);
    assert_eq!(
        result.formatted,
        "my$x=1;\nif ($ok) {\n    return 1;\n} elsif ($maybe) {\n    return 2;\n} else {\n    return 0;\n}\n"
    );
    assert_eq!(result.edits.len(), 1);
    assert_eq!(result.edits[0].range, range);
    assert_eq!(
        result.edits[0].new_text,
        "if ($ok) {\n    return 1;\n} elsif ($maybe) {\n    return 2;\n} else {\n    return 0;\n}"
    );
}

/// Format `source`, then check that the second pass changes nothing and is
/// recognized as already formatted rather than refused.
fn format_to_fixed_point(source: &str, config: &FormatConfig) -> String {
    let formatter = NativeFormatter::new();
    let context = FormatContext::default();
    let first = formatter.format_document_typed(source, config, &context);
    assert_eq!(first.outcome.disposition, FormatDisposition::Applied, "source: {source}");
    let formatted = first.result.formatted;

    let second = formatter.format_document_typed(&formatted, config, &context);
    assert_eq!(
        second.outcome.disposition,
        FormatDisposition::NoChange,
        "second pass over: {formatted}"
    );
    assert_eq!(second.result.formatted, formatted);

    let code = |text: &str| text.split_whitespace().collect::<String>();
    assert_eq!(code(&formatted), code(source), "only whitespace may move");
    formatted
}

#[test]
fn native_formatter_formats_everyday_list_operators_and_pairs() {
    let cases = [
        (
            "my @a = map {$_*2} grep {$_>1} (1,2,3);\n",
            "my @a = map { $_ * 2 } grep { $_ > 1 } (1, 2, 3);\n",
        ),
        ("my %h=(a=>1,b=>2);\n", "my %h = (a => 1, b => 2);\n"),
        ("my %seen=map{$_=>1} @x;\n", "my %seen = map { $_ => 1 } @x;\n"),
        ("my @n=sort {$a<=>$b} @x;\n", "my @n = sort { $a <=> $b } @x;\n"),
        ("my @r=reverse sort keys %h;\n", "my @r = reverse sort keys %h;\n"),
        ("my @g=grep {$_ eq 'a'} @x;\n", "my @g = grep { $_ eq 'a' } @x;\n"),
        ("configure($x+1,name=>'a');\n", "configure($x + 1, name => 'a');\n"),
    ];
    for (source, expected) in cases {
        assert_eq!(format_to_fixed_point(source, &FormatConfig::default()), expected);
    }
}

#[test]
fn native_formatter_keeps_a_missing_final_semicolon_missing() {
    assert_eq!(
        format_to_fixed_point("sub  f{my($x)=@_;return $x+1}\n", &FormatConfig::default()),
        "sub f {\n    my ($x) = @_;\n    return $x + 1\n}\n"
    );
    // Nested braces must not be mistaken for the end of the one-line body.
    assert_eq!(
        format_to_fixed_point(
            "if($x){my @y=map{lc($_)} @z;return @y}else{return 0}\n",
            &FormatConfig::default()
        ),
        "if ($x) {\n    my @y = map { lc($_) } @z;\n    return @y\n} else {\n    return 0\n}\n"
    );
}

#[test]
fn native_formatter_does_not_treat_a_continued_line_as_an_unterminated_statement() {
    // `foo(1)` lacks a semicolon because the statement goes on, so neither its
    // spacing nor its hand-aligned indentation may be touched.
    let source = "sub f {\n    my $x =\n          foo( 1 )\n}\n";
    let result = NativeFormatter::new().format_document(source, &FormatConfig::default());
    assert_eq!(result.formatted, source);

    let source = "sub f {\n    return foo( 1 )\n        . bar();\n}\n";
    let result = NativeFormatter::new().format_document(source, &FormatConfig::default());
    assert_eq!(result.formatted, source);
}

#[test]
fn native_formatter_normalizes_multiline_block_headers() {
    let source = concat!(
        "for my $k(sort keys %h){\n",
        "if( $k ){\n",
        "print $k;\n",
        "}elsif($x){\n",
        "next;\n",
        "}else{\n",
        "last;\n",
        "}\n",
        "}\n",
        "for(@x){\n",
        "print $_;\n",
        "}\n",
        "sub  f{\n",
        "return 1;\n",
        "}\n",
    );
    assert_eq!(
        format_to_fixed_point(source, &FormatConfig::default()),
        concat!(
            "for my $k (sort keys %h) {\n",
            "    if ($k) {\n",
            "        print $k;\n",
            "    } elsif ($x) {\n",
            "        next;\n",
            "    } else {\n",
            "        last;\n",
            "    }\n",
            "}\n",
            "for (@x) {\n",
            "    print $_;\n",
            "}\n",
            "sub f {\n",
            "    return 1;\n",
            "}\n",
        )
    );
}

#[test]
fn native_formatter_leaves_a_comment_aligned_after_a_canonical_header() {
    let source = "if ($x) {      # aligned by hand\n    $y = 1;\n}\n";
    let result = NativeFormatter::new().format_document(source, &FormatConfig::default());
    assert_eq!(result.formatted, source);
}

#[test]
fn native_formatter_still_refuses_list_operator_forms_it_cannot_lay_out() {
    let sources = [
        "my @a = map {my $y=$_;$y} @x;\n",
        "my $x = $y ? 1 : 2;\n",
        "my $x = $h{-key};\n",
        "print $fh {a};\n",
        "my @a = (1,2,);\n",
        "my @s = sort   by_num @x;\n",
    ];
    for source in sources {
        let typed = NativeFormatter::new().format_document_typed(
            source,
            &FormatConfig::default(),
            &FormatContext::default(),
        );
        assert_eq!(typed.outcome.disposition, FormatDisposition::Refused, "source: {source}");
        assert_eq!(typed.result.formatted, source);
    }
}

#[test]
fn native_range_formatter_formats_selected_everyday_lines() {
    let source = "my $keep=1;\nmy @a=map{$_*2} @x;\nsub f{my($x)=@_;return $x}\n";
    let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(3, 0));
    let result = NativeFormatter::new().format_range(source, range, &FormatConfig::default());
    assert_eq!(
        result.formatted,
        "my $keep=1;\nmy @a = map { $_ * 2 } @x;\nsub f {\n    my ($x) = @_;\n    return $x\n}\n"
    );
}

#[test]
fn native_formatter_never_drops_a_comment_after_a_quote_named_variable() {
    // `$"`, `$'`, and `` $` `` look like the start of a string to a scanner.
    let sources = [
        "sub f {\n    return join($\", @x) # keep\n}\n",
        "my %h = (sep => $\"); # keep\n",
        "my @a=map{$_.$`} @x; # keep\n",
        "if($x eq $\"){ # keep\n}\n",
        "my $s=$'; # keep\n",
    ];
    for source in sources {
        let result = NativeFormatter::new().format_document(source, &FormatConfig::default());
        assert!(result.formatted.contains("# keep\n"), "{source} became {}", result.formatted);
    }
}

#[test]
fn native_formatter_keeps_spacing_that_selects_a_filehandle() {
    let sources = [
        "print $fh -1;\n",
        "print $fh .5;\n",
        "print OUT.5;\n",
        "print $fh %h;\n",
        "print $fh *STDOUT;\n",
        "print($fh -1);\n",
        "printf STDOUT (\"x\", 1);\n",
        "sub f{print $fh -1}\n",
        "sub f {\n    print $fh -1\n}\n",
    ];
    for source in sources {
        let result = NativeFormatter::new().format_document(source, &FormatConfig::default());
        assert_eq!(result.formatted, source);
    }
    // Without the space, or with it on both sides, only the operator reading
    // is possible.
    assert_eq!(format_to_fixed_point("print $x-1;\n", &FormatConfig::default()), "print $x - 1;\n");
    assert_eq!(
        format_to_fixed_point("print $x .\"\\n\";\n", &FormatConfig::default()),
        "print $x . \"\\n\";\n"
    );
}

#[test]
fn native_formatter_keeps_the_alignment_of_a_continued_statement() {
    // The last line parses by itself, but belongs to the statement above it.
    let source = "sub f {\n    my $x = $y ||\n        foo(a => 1);\n}\n";
    let result = NativeFormatter::new().format_document(source, &FormatConfig::default());
    assert_eq!(result.formatted, source);
}

#[test]
fn native_formatter_keeps_spacing_that_selects_a_comparator() {
    for source in [
        "my @a = sort $cmp -1,2;\n",
        "my @a = sort $cmp .5,2;\n",
        "my @a = sort($cmp -1,2);\n",
        "system($shell -1,2);\n",
    ] {
        let result = NativeFormatter::new().format_document(source, &FormatConfig::default());
        assert_eq!(result.formatted, source);
    }
    assert_eq!(
        format_to_fixed_point("my @a = sort $x-1,2;\n", &FormatConfig::default()),
        "my @a = sort $x - 1, 2;\n"
    );
}

#[test]
fn native_formatter_keeps_spacing_that_makes_an_argument_of_a_term() {
    // With `sub foo;` in scope, `foo -2` is `foo(-2)` and `foo.2` is `foo(.2)`.
    for source in ["my $x = foo -2;\n", "my $x = foo .5;\n", "bar(foo.2);\n", "bar(1, foo -2);\n"] {
        let result = NativeFormatter::new().format_document(source, &FormatConfig::default());
        assert_eq!(result.formatted, source);
    }
    assert_eq!(
        format_to_fixed_point("my $x = foo-2;\n", &FormatConfig::default()),
        "my $x = foo - 2;\n"
    );
}

#[test]
fn native_formatter_never_formats_heredoc_text() {
    let openers = [
        ("my $t = <<\\EOT;", "EOT"),
        ("my $t = <<\"\";", ""),
        ("my $t = <<'--';", "--"),
        ("my $t = <<\"123\";", "123"),
        ("my $t = <<\"END OF TEXT\";", "END OF TEXT"),
        ("my $t = <<\"=pod\";", "=pod"),
        ("my $t = <<~XYZ;", "XYZ"),
        ("my $t = 1<<2 . <<EOT;", "EOT"),
        ("my $t = '<<' . <<EOT;", "EOT"),
        ("my $t = <<\"--\" . <<'';", "--\n$b=3;\n"),
    ];
    for (opener, terminator) in openers {
        // `EOT ` with a trailing space does not end the text.
        let text = format!("{opener}\n$a=1;\nEOT \n$a=2;\n{terminator}\n");
        let result = NativeFormatter::new()
            .format_document(&format!("{text}$c=4;\n"), &FormatConfig::default());
        assert_eq!(result.formatted, format!("{text}$c = 4;\n"));
    }
}

#[test]
fn native_formatter_leaves_a_possible_pattern_after_a_sub_name_alone() {
    // With `ok` imported, all three lines are one pattern.
    let pattern = "ok /a\n$x=1;\nb/x;\n";
    let source = format!("{pattern}$y=2;\n");
    let result = NativeFormatter::new().format_document(&source, &FormatConfig::default());
    assert_eq!(result.formatted, format!("{pattern}$y = 2;\n"));
}

#[test]
fn native_formatter_formats_element_access_and_operator_chains() {
    let cases = [
        ("$h{a}=1;\n", "$h{a} = 1;\n"),
        ("my $v=$r->{x}[0]{ 'k' };\n", "my $v = $r->{x}[0]{'k'};\n"),
        ("$self->{n}=$self->{n}+1;\n", "$self->{n} = $self->{n} + 1;\n"),
        ("my $t=$x+$y*2-1;\n", "my $t = $x + $y * 2 - 1;\n"),
        ("my $half=$x/2;\n", "my $half = $x / 2;\n"),
        ("$self->run($a,k=>$c->{d});\n", "$self->run($a, k => $c->{d});\n"),
        ("my $o=Foo::Bar->new(n=>1)->build;\n", "my $o = Foo::Bar->new(n => 1)->build;\n"),
        (
            "my @s=sort {$h{$a}<=>$h{$b}} keys %h;\n",
            "my @s = sort { $h{$a} <=> $h{$b} } keys %h;\n",
        ),
        (
            "if($x->{a}&&$y[0]||$z){return $x->name}\n",
            "if ($x->{a} && $y[0] || $z) {\n    return $x->name\n}\n",
        ),
    ];
    for (source, expected) in cases {
        assert_eq!(format_to_fixed_point(source, &FormatConfig::default()), expected);
    }
}

#[test]
fn native_formatter_does_not_turn_a_bareword_argument_into_an_operator() {
    // `foo` may be a declared sub, whose argument starts at `/`, `.5`, or `-1`.
    for statement in [
        "my $v=foo /x/i;",
        "return foo /x/i;",
        "$h{a}=foo .5;",
        "$self->run(foo /x/i);",
        "my $v=1+foo /x/i;",
        "my $v=foo -1;",
    ] {
        let source = format!("sub foo;\n{statement}\n");
        let result = NativeFormatter::new().format_document(&source, &FormatConfig::default());
        assert_eq!(result.formatted, source);
    }
}

#[test]
fn native_formatter_does_not_break_inside_an_operator_chain() {
    let config = FormatConfig { line_width: 30, ..FormatConfig::default() };
    assert_eq!(
        format_to_fixed_point("my $total=$self->alpha($one,$two)+$self->beta($x)+1;\n", &config),
        "my $total = $self->alpha($one, $two) + $self->beta($x) + 1;\n"
    );
}

#[test]
fn native_formatter_does_not_respace_a_file_test() {
    for source in ["print OUT-e;\n", "print $fh-e;\n", "my $x = foo-e;\n"] {
        let result = NativeFormatter::new().format_document(source, &FormatConfig::default());
        assert_eq!(result.formatted, source);
    }
}

#[test]
fn native_formatter_formats_after_text_that_only_resembles_a_literal() {
    for (source, expected) in [
        ("print \"<<\", $x, \"\\n\";\n$y=1;\n", "print \"<<\", $x, \"\\n\";\n$y = 1;\n"),
        ("$a = 'x <<EOT';\n$y=1;\n", "$a = 'x <<EOT';\n$y = 1;\n"),
        (
            "sub f {\n    $n = $x->size /2;\n    $y=1;\n}\n$z = '/';\n",
            "sub f {\n    $n = $x->size / 2;\n    $y = 1;\n}\n$z = '/';\n",
        ),
    ] {
        assert_eq!(format_to_fixed_point(source, &FormatConfig::default()), expected);
    }
}

#[test]
fn native_formatter_keeps_heredoc_text_opened_inside_a_string() {
    let source = "my $t = \"@{[<<EOT]}\";\n$a=1;\nEOT\n";
    let result = NativeFormatter::new().format_document(source, &FormatConfig::default());
    assert_eq!(result.formatted, source);
}
