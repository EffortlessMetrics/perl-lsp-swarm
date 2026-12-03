//! Independent byte coordinates and revision vectors for the v1 lexer boundary.
use perl_lexer::tokenizer::projection::{
    LexedParserInput, MarkerKind, ProjectionError, derive_parser_input,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn exact_geometry_and_revision_exclude_payload_only() -> TestResult {
    let source = "say 1;\n__DATA__ \t\r\n雪";
    let observed = derive_parser_input(source)?;
    assert_eq!(observed.executable(), "say 1;\n");
    assert_eq!(observed.executable_range(), 0..7);
    assert_eq!(observed.tokens_examined(), 4);
    let marker = observed.marker().ok_or("expected DATA")?;
    assert_eq!(marker.kind(), MarkerKind::Data);
    assert_eq!(marker.keyword(), 7..15);
    assert_eq!(marker.header(), 7..17);
    assert_eq!(marker.newline(), 17..19);
    assert_eq!(marker.payload(), 19..22);
    let golden = "4bd68909149e34221daecf3d543c6b11fb1b4808a63049d4183f3a998f93de15";
    assert_eq!(hex(observed.revision().as_bytes()), golden);
    for other in ["say 1;\n__DATA__ \t\r\n", "say 1;\n__DATA__ \t\r\nother\n__END__"] {
        assert_eq!(derive_parser_input(other)?.revision(), observed.revision());
    }
    for other in [
        "say 1;\n",
        "say 1;\n__END__ \t\r\n",
        "say 1;\n__DATA__\r\n",
        "say 1;\n__DATA__ \t\n",
        "say 2;\n__DATA__ \t\r\n",
    ] {
        assert_ne!(derive_parser_input(other)?.revision(), observed.revision());
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn boundaries_are_half_open_utf8_offsets() -> TestResult {
    for ending in ["", "\n", "\r", "\r\n"] {
        let source = format!("__END__{ending}");
        let result = derive_parser_input(&source)?;
        assert_eq!(result.executable(), "");
        let marker = result.marker().ok_or("expected END")?;
        assert_eq!(marker.kind(), MarkerKind::End);
        assert_eq!(marker.header(), 0..7);
        assert_eq!(marker.newline(), 7..7 + ending.len());
        assert_eq!(marker.payload(), source.len()..source.len());
    }
    for prefix in ["", "say '雪';\r", "\u{feff}say '雪';\n"] {
        let source = format!("{prefix}__DATA__\n__END__\n");
        assert_eq!(derive_parser_input(&source)?.executable(), prefix);
    }
    for source in ["", "__DATA___\n", "__END__junk\n", "__END__ trailing\n"] {
        let result = derive_parser_input(source)?;
        assert_eq!(result.executable(), source);
        assert!(result.marker().is_none());
    }
    Ok(())
}

#[test]
fn only_a_lexically_active_marker_ends_the_prefix() -> TestResult {
    for prefix in [
        "my $x = 'a\n__END__\nb';\n",
        "my $x = \"a\n__END__\nb\";\n",
        "my $x = `a\n__END__\nb`;\n",
        "my $x = q{a\n__END__\nb};\n",
        "my $x = qq{a\n__END__\nb};\n",
        "my @x = qw{a\n__END__\nb};\n",
        "my $x = qx{a\n__END__\nb};\n",
        "my $x = qr{a\n__END__\nb};\n",
        "$x =~ /a\n__END__\nb/;\n",
        "$x =~ s{a\n__END__\nb}{x};\n",
        "$x =~ tr{a\n__END__\nb}{x};\n",
        "my $x = <<'EOF';\n__END__\nEOF\n",
        "my $x = <<'__END__';\nbody\n__END__\n",
        "=pod\n__END__\n=cut\n",
        "# __END__\n",
        "my $number = 4 / 2;\n",
    ] {
        let source = format!("{prefix}__DATA__\npayload");
        assert_eq!(derive_parser_input(&source)?.executable(), prefix);
    }
    Ok(())
}

#[test]
fn ambiguity_or_unobserved_context_cannot_supply_a_revision() {
    for source in [
        "my $x = 'unfinished",
        "my $x = 'unfinished\n__DATA__\n",
        "my $x = <<'EOF';\n",
        "my $x = <<'EOF';\n__END__\n",
    ] {
        assert!(
            matches!(derive_parser_input(source), Err(ProjectionError::AmbiguousLexicalState)),
            "{source:?}"
        );
    }
    // The standalone lexer has no parser-driven format context. V1 may refuse
    // this class, but it must never truncate at the embedded marker.
    assert!(matches!(
        derive_parser_input("format STDOUT =\n__DATA__\n.\n"),
        Err(ProjectionError::UnsupportedContext)
    ));
}

#[test]
fn executable_bytes_remain_borrowed_from_the_supplied_subject() -> TestResult {
    fn assert_view(source: &str, view: LexedParserInput<'_>) {
        assert_eq!(view.executable().as_ptr(), source.as_ptr());
        assert_eq!(source.get(view.executable_range()), Some(view.executable()));
    }
    let source = String::from("say 1;\n__END__\ndata");
    assert_view(&source, derive_parser_input(&source)?);
    Ok(())
}

#[test]
fn missing_parser_context_cannot_promote_an_embedded_marker() {
    for source in [
        "if (1) { }\n/a\n__END__\nb/;\nprint \"AFTER\";\n__DATA__\ntail",
        "my $x = q Xa\n__END__\nbX;\nprint \"AFTER\";\n__DATA__\ntail",
        "CORE::format STDOUT =\n__END__\n.\nprint \"AFTER\";\n__DATA__\ntail",
        "print defined(fileno(DATA)) ? \"ACTIVE\" : \"NONE\";\n=custom\n__DATA__\nend",
        "sub f { }\nf /a\n__END__\nb/;\nprint \"AFTER\";\n__DATA__\ntail",
        "my $s = CORE::q{a\n__END__\nb};\nprint \"AFTER\";\n__DATA__\ntail",
        "sub f { }\nf <<'E';\n__END__\nE\nprint \"AFTER\";\n__DATA__\ntail",
    ] {
        assert!(
            matches!(derive_parser_input(source), Err(ProjectionError::UnsupportedContext)),
            "{source:?}"
        );
    }
}

#[test]
fn the_lexer_policy_is_separate_from_the_complete_content_digest() -> TestResult {
    use perl_source_identity::ContentDigest;

    let source = "say 1;\n";
    let parser_input = derive_parser_input(source)?.revision();
    let full_digest = ContentDigest::of_bytes(source.as_bytes());
    assert_ne!(format!("sha256:{}", hex(parser_input.as_bytes())), full_digest.as_wire());
    let a = "say 1;\n__DATA__\na";
    let b = "say 1;\n__DATA__\nb";
    assert_eq!(derive_parser_input(a)?.revision(), derive_parser_input(b)?.revision());
    assert_ne!(ContentDigest::of_bytes(a.as_bytes()), ContentDigest::of_bytes(b.as_bytes()));
    Ok(())
}

#[test]
fn rejected_marker_tokens_cannot_hide_a_later_active_marker() {
    for source in ["  __END__\ncode;\n__DATA__\npayload", "\u{feff}__END__\n__DATA__\npayload"] {
        match derive_parser_input(source) {
            Ok(input) => {
                assert_eq!(input.marker().map(|marker| marker.kind()), Some(MarkerKind::Data))
            }
            Err(error) => assert_eq!(error, ProjectionError::UnsupportedContext),
        }
    }
}
