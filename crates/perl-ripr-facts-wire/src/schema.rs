use perl_source_identity::ContentDigest;
use serde_json::Value;

use crate::model::{FactsPacketV2, WIRE_SCHEMA_ID, WIRE_SCHEMA_VERSION};

fn sort_object_keys(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> =
                map.into_iter().map(|(key, value)| (key, sort_object_keys(value))).collect();
            entries.sort_by(|(left, _), (right, _)| left.cmp(right));
            entries.into_iter().collect::<serde_json::Map<String, Value>>().into()
        }
        Value::Array(values) => Value::Array(values.into_iter().map(sort_object_keys).collect()),
        scalar => scalar,
    }
}

/// Generates the complete JSON Schema document from the Rust type authority.
///
/// Callers that need the repository artifact use
/// [`try_generated_schema_json_pretty`]; tests compare that byte surface so
/// schema drift cannot be repaired by hand-editing JSON.
///
/// # Errors
///
/// Returns the serialization error if the generated in-memory schema cannot be
/// represented as JSON. Generated schemars output is expected to serialize;
/// the fallible surface avoids hiding an implementation defect in a panic.
pub fn try_schema_json() -> Result<Value, serde_json::Error> {
    let mut schema = serde_json::to_value(schemars::schema_for!(FactsPacketV2))?;
    if let Some(object) = schema.as_object_mut() {
        object.insert("$id".to_owned(), Value::String(WIRE_SCHEMA_ID.to_owned()));
        object.insert("title".to_owned(), Value::String("ripr-perl-facts-v2".to_owned()));
        object.insert(
            "description".to_owned(),
            Value::String(format!(
                "Generated from perl-ripr-facts-wire Rust types for {WIRE_SCHEMA_VERSION}."
            )),
        );
    }
    Ok(sort_object_keys(schema))
}

/// Canonical newline-terminated pretty JSON used by the checked-in schema artifact.
///
/// This is the schema artifact serialization surface only; it is not packet
/// canonicalization and does not implement #9276's packet digest algorithm.
///
/// # Errors
///
/// Returns the serialization error if the generated schema cannot be emitted.
pub fn try_generated_schema_json_pretty() -> Result<String, serde_json::Error> {
    let mut out = serde_json::to_string_pretty(&try_schema_json()?)?;
    out.push('\n');
    Ok(out)
}

/// Content digest of the generated schema artifact bytes.
///
/// This identifies the schema artifact. It is deliberately distinct from packet
/// digest calculation, which remains a #9276 concern.
///
/// # Errors
///
/// Returns the schema generation or serialization error when the artifact
/// bytes cannot be produced.
pub fn try_generated_schema_digest() -> Result<ContentDigest, serde_json::Error> {
    Ok(ContentDigest::of_bytes(try_generated_schema_json_pretty()?.as_bytes()))
}
