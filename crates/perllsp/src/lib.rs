#![warn(missing_docs)]
#![cfg_attr(clippy, allow(missing_docs))]
// The package README is the single owner of the product documentation, so the
// crates.io page and the docs.rs landing page cannot drift apart. Only the Rust
// API navigation below, which needs intra-doc links, is written here.
#![doc = include_str!("../README.md")]
//!
//! # Rust API
//!
//! Most people need only the `perllsp` command described above. This crate also
//! re-exports the whole [`perl-lsp-rs`](https://docs.rs/perl-lsp-rs) library, so a Rust
//! program can host the server itself:
//!
//! - [`run_stdio`] serves one editor over standard input and output.
//! - [`run_cli`] runs the same command line as the `perllsp` binary.
//! - [`LspServer`] is the server, for hosts that own the message loop.
//! - [`JsonRpcRequest`], [`JsonRpcResponse`], and [`JsonRpcError`] are the message types.
//!
//! To embed the server without the product package, depend on `perl-lsp-rs` directly.
//! The API is pre-1.0 and can change between minor releases.

#![deny(unsafe_code)]
#![deny(clippy::map_err_ignore)] // Cohort C0 activation (#12598): census-clean on all targets; new findings move the crate to C1.

/// Claude plugin/server compatibility contracts consumed by setup and support surfaces.
pub mod claude_compat;

pub use perl_lsp::*;
