use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Zero- or one-based line numbering for a display projection.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum LineBase {
    Zero,
    One,
}

/// Zero- or one-based column numbering for a display projection.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ColumnBase {
    Zero,
    One,
}

/// Encoding unit used by display columns.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ColumnEncoding {
    Utf8Bytes,
    Utf16CodeUnits,
}

/// Authoritative byte-offset range. End is exclusive.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct ByteRange {
    #[schemars(range(max = u64::MAX))]
    pub start_byte: u64,
    #[schemars(range(max = u64::MAX))]
    pub end_byte: u64,
}

/// Display position whose line/column basis is carried by the enclosing range.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct DisplayPosition {
    #[schemars(range(max = u64::MAX))]
    pub line: u64,
    #[schemars(range(max = u64::MAX))]
    pub column: u64,
}

/// Display projection endpoints. End is exclusive.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct DisplayRange {
    pub start: DisplayPosition,
    pub end: DisplayPosition,
    pub line_base: LineBase,
    pub column_base: ColumnBase,
    pub column_encoding: ColumnEncoding,
}

/// A source range with authoritative byte offsets and an explicitly described
/// optional display projection. Consumers never infer line base, column base,
/// or column encoding; those bases live on the display projection itself.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct SourceRange {
    pub byte: ByteRange,
    pub display: Option<DisplayRange>,
}
