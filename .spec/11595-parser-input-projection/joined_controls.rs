// At the combined projection/snapshot candidate, copy this file into
// crates/perl-parser/tests/joined_controls.rs and enable the incremental feature.
use perl_lexer::tokenizer::projection::derive_parser_input;
use perl_parser::incremental::{ParseGeneration, ParseSnapshot, ParseSnapshotValidationError};

#[test]
fn projected_bytes_and_native_operations_are_checked_separately() -> anyhow::Result<()> {
    let original = "sub apple { 1 }\n__DATA__\na";
    let edited = "sub apple { 1 }\n__DATA__\nb";
    let other = "sub berry { 2 }\n__DATA__\na";
    let original_view = derive_parser_input(original)?;
    let edited_view = derive_parser_input(edited)?;
    let other_view = derive_parser_input(other)?;
    assert_eq!(original_view.executable(), "sub apple { 1 }\n");
    assert_eq!(original_view.revision(), edited_view.revision());
    assert_ne!(original_view.revision(), other_view.revision());

    let a = ParseSnapshot::parse_fresh(original_view.executable(), ParseGeneration::INITIAL);
    let b = ParseSnapshot::parse_fresh(edited_view.executable(), ParseGeneration::INITIAL);
    let c = ParseSnapshot::parse_fresh(other_view.executable(), ParseGeneration::INITIAL);
    a.validate_for_operation(original_view.executable(), a.operation_id())?;
    b.validate_for_operation(edited_view.executable(), b.operation_id())?;
    c.validate_for_operation(other_view.executable(), c.operation_id())?;
    assert_eq!(a.config_identity(), b.config_identity());
    assert_eq!(a.parse_output().ast, b.parse_output().ast);
    assert_ne!(a.parse_output().ast.to_sexp(), c.parse_output().ast.to_sexp());
    assert!(matches!(
        a.validate_for_operation(original, a.operation_id()),
        Err(ParseSnapshotValidationError::SourceLength { .. })
    ));
    assert!(matches!(
        c.validate_for_operation(original_view.executable(), c.operation_id()),
        Err(ParseSnapshotValidationError::ContentDigest { .. })
    ));
    assert!(matches!(
        b.validate_for_operation(original_view.executable(), a.operation_id()),
        Err(ParseSnapshotValidationError::Operation { .. })
    ));
    Ok(())
}
