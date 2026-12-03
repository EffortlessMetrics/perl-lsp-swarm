// Independent public-API controls for the snapshot producer. Copy into
// crates/perl-parser/tests/operation_controls.rs and select --features incremental.
use perl_parser::incremental::{ParseGeneration, ParseSnapshot, ParseSnapshotStrategy};
use perl_parser::{Parser, util::code_slice};

const DOCUMENT: &str = "my $apple = 1;\n__DATA__\npayload\n";
const PREFIX: &str = "my $apple = 1;\n";
const OTHER: &str = "my $berry = 2;\n";

fn labelled(label: &str, parsed: &str) -> ParseSnapshot {
    let output = Parser::new(parsed).parse_with_recovery();
    ParseSnapshot::from_output(
        label,
        ParseGeneration::INITIAL,
        ParseSnapshotStrategy::Fresh,
        output,
    )
}

#[test]
fn genuine_prefix_accepts_its_bytes_and_rejects_the_full_document() {
    assert_eq!(code_slice(DOCUMENT), PREFIX);
    let snapshot = labelled(PREFIX, code_slice(DOCUMENT));
    assert!(snapshot.validate_against(PREFIX).is_ok());
    assert!(snapshot.validate_against(DOCUMENT).is_err());
}

#[test]
fn prefix_labelled_as_the_full_document_must_be_refused() {
    let snapshot = labelled(DOCUMENT, code_slice(DOCUMENT));
    assert!(
        snapshot.validate_against(DOCUMENT).is_err(),
        "prefix output accepted as full document"
    );
}

#[test]
fn unrelated_output_labelled_as_the_genuine_prefix_must_be_refused() {
    assert_eq!(PREFIX.len(), OTHER.len());
    let genuine = labelled(PREFIX, PREFIX);
    let substituted = labelled(PREFIX, OTHER);
    assert_ne!(genuine.parse_output().ast.to_sexp(), substituted.parse_output().ast.to_sexp());
    assert!(
        substituted.validate_against(PREFIX).is_err(),
        "unrelated AST accepted as the genuine prefix"
    );
}
