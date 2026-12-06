use std::fmt;

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};

fn valid_prefixed_id(value: &str, prefix: &str) -> bool {
    let Some(hex) = value.strip_prefix(prefix) else { return false };
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

macro_rules! wire_id {
    ($name:ident, $prefix:literal, $schema_name:literal, $doc:literal) => {
        #[doc = $doc]
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Parses a validating wire identity without normalization.
            #[must_use]
            pub fn parse(value: impl Into<String>) -> Option<Self> {
                let value = value.into();
                valid_prefixed_id(&value, concat!($prefix, ":sha256:")).then_some(Self(value))
            }

            /// Constructs an identity from already validated material.
            ///
            /// Returns `None` when the digest is not exactly 64 lowercase hex digits.
            #[must_use]
            pub fn from_sha256_hex(hex: &str) -> Option<Self> {
                Self::parse(format!(concat!($prefix, ":sha256:{}"), hex))
            }

            /// Borrows the canonical wire spelling.
            #[must_use]
            pub fn as_str(&self) -> &str { &self.0 }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(deserializer)?;
                Self::parse(raw.clone()).ok_or_else(|| {
                    D::Error::custom(format!(
                        concat!("invalid ", $schema_name, "; expected `", $prefix, ":sha256:<64 lowercase hex digits>`")
                    ))
                })
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.0) }
        }

        impl JsonSchema for $name {
            fn schema_name() -> std::borrow::Cow<'static, str> { $schema_name.into() }
            fn json_schema(_gen: &mut schemars::SchemaGenerator) -> Schema {
                schemars::json_schema!({
                    "type": "string",
                    "pattern": concat!("^", $prefix, ":sha256:[0-9a-f]{64}$")
                })
            }
        }
    };
}

wire_id!(PacketId, "packet", "PacketId", "Validated v2 packet identity.");
wire_id!(SnapshotId, "snapshot", "SnapshotId", "Validated analysis snapshot identity.");
wire_id!(ShardSetId, "shardset", "ShardSetId", "Validated shard-set identity.");
wire_id!(
    LogicalOwnerId,
    "logical-owner",
    "LogicalOwnerId",
    "Validated logical owner identity independent of source position."
);
wire_id!(SourceAnchorId, "anchor", "SourceAnchorId", "Validated source-anchor identity.");
wire_id!(FileFactId, "file", "FileFactId", "Validated file fact identity.");
wire_id!(OwnerFactId, "owner", "OwnerFactId", "Validated owner fact-instance identity.");
wire_id!(ChangeFactId, "change", "ChangeFactId", "Validated change fact identity.");
wire_id!(TestFactId, "test", "TestFactId", "Validated test fact identity.");
wire_id!(SubtestFactId, "subtest", "SubtestFactId", "Validated subtest fact identity.");
wire_id!(OracleFactId, "oracle", "OracleFactId", "Validated oracle fact identity.");
wire_id!(RelationFactId, "relation", "RelationFactId", "Validated relation fact identity.");
wire_id!(
    BoundaryFactId,
    "boundary",
    "BoundaryFactId",
    "Validated semantic-boundary fact identity."
);
wire_id!(
    VerifyCandidateFactId,
    "verify",
    "VerifyCandidateFactId",
    "Validated verify-candidate fact identity."
);
wire_id!(LimitationFactId, "limitation", "LimitationFactId", "Validated limitation fact identity.");
wire_id!(ProvenanceFactId, "prov", "ProvenanceFactId", "Validated provenance fact identity.");
