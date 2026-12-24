use perl_parser_core::{SourceRegionIndex, SourceRegionKind};

#[test]
fn last_index_preserves_code_up_to_the_real_comment() -> Result<(), &'static str> {
    for term in ["$#array", "$#_", "$#{$ref}", "$#$ref", "$#q", "$#Pkg::array"] {
        let source = format!("my $n = {term}; target_sub(); # comment\n");
        let index = SourceRegionIndex::build(&source);
        for needle in [term, "target_sub", "# comment"] {
            let start = source.find(needle).ok_or("missing sample")?;
            let kind = if needle == "# comment" {
                SourceRegionKind::LineComment
            } else {
                SourceRegionKind::Code
            };
            for offset in start..start + needle.len() {
                assert_eq!(index.kind_at_offset(offset), kind, "{source:?} at byte {offset}");
            }
        }
    }
    Ok(())
}

#[test]
fn dollar_adjacent_comments_and_literal_lookalikes_keep_their_kind() -> Result<(), &'static str> {
    for (source, needle, kind) in [
        ("my $pid = $$#comment\n;", "#comment", SourceRegionKind::LineComment),
        ("my $s = q$foo$#comment\n;", "#comment", SourceRegionKind::LineComment),
        ("my $n = $#a#comment\n;", "#comment", SourceRegionKind::LineComment),
        ("my $s = '$#array';", "$#array", SourceRegionKind::StringLiteral),
        ("my $s = q{$#array};", "$#array", SourceRegionKind::QuoteLike),
        (
            "my $i = $#a; my $s = \"\n# literal\n\"; #comment",
            "#comment",
            SourceRegionKind::LineComment,
        ),
    ] {
        let start = source.find(needle).ok_or("missing sample")?;
        assert_eq!(SourceRegionIndex::build(source).kind_at_offset(start), kind, "{source:?}");
    }
    Ok(())
}
