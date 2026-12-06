//! Dependency-light typed authority for the `ripr-perl-facts-v2` wire contract.
//!
//! This crate is intentionally below parser, workspace, LSP/DAP, runtime, and
//! execution layers. It defines the serde-backed types consumed and produced
//! across repositories, generates JSON Schema from those types, and exposes
//! the schema artifact digest surface. It does not implement canonical packet
//! serialization, packet digest calculation, full structural validation, or
//! producer migration.

#![forbid(unsafe_code)]

macro_rules! strict_unit_enum {
    ($(#[$meta:meta])* $vis:vis $name:ident, $($variant:ident => $wire:literal),+ $(,)?) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, schemars::JsonSchema)]
        $vis enum $name { $(#[serde(rename = $wire)] $variant),+ }

        impl $name {
            fn from_wire_str(value: &str) -> Option<Self> {
                match value {
                    $($wire => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = <String as serde::Deserialize>::deserialize(deserializer)?;
                Self::from_wire_str(&raw).ok_or_else(|| {
                    <D::Error as serde::de::Error>::unknown_variant(&raw, &[$($wire),+])
                })
            }
        }
    };
}

mod ids;
mod model;
mod ranges;
mod schema;

pub use ids::*;
pub use model::*;
pub use ranges::*;
pub use schema::{try_generated_schema_digest, try_generated_schema_json_pretty, try_schema_json};
