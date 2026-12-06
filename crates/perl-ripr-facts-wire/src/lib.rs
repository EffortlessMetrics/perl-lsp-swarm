//! Dependency-light typed authority for the `ripr-perl-facts-v2` wire contract.
//!
//! This crate is intentionally below parser, workspace, LSP/DAP, runtime, and
//! execution layers. It defines the serde-backed types consumed and produced
//! across repositories, generates JSON Schema from those types, and exposes
//! the schema artifact digest surface. It does not implement canonical packet
//! serialization, packet digest calculation, full structural validation, or
//! producer migration.

#![forbid(unsafe_code)]

mod ids;
mod model;
mod ranges;
mod schema;

pub use ids::*;
pub use model::*;
pub use ranges::*;
pub use schema::{try_generated_schema_digest, try_generated_schema_json_pretty, try_schema_json};
