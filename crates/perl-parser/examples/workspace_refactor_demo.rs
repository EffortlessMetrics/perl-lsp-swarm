//! Demo of workspace-wide refactoring capabilities
//!
//! Run with: cargo run -p perl-parser --example workspace_refactor_demo
//!
//! Note: This demo is currently disabled due to API changes.
//! The workspace refactoring features are being refactored.

//! Output is this demo's product on stdout, so the workspace print_stdout deny is opted out here.
#![allow(clippy::print_stdout)]

fn main() {
    println!("Workspace refactoring demo is currently disabled.");
    println!("The workspace refactoring API is being updated.");
    println!("Please check back in a future version.");
}

// Original code preserved below for reference
/*
use perl_parser::{
    workspace_index::{WorkspaceIndex, SymbolKind},
    workspace_refactor::{WorkspaceRefactor, RefactorResult},
    import_optimizer::{ImportOptimizer, ImportAnalysis},
    dead_code_detector::{DeadCodeDetector, generate_report},
};
use std::path::Path;
use std::fs;
use std::time::Instant;

// ... rest of original implementation ...
*/
