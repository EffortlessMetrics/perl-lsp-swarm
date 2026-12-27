//! Asserts the dependency-light contract for the shared v2 wire crate.
//!
//! The contract fails closed: if `cargo tree` cannot run, dependency-lightness
//! is unproven rather than assumed.
#![allow(clippy::panic)]
#![deny(clippy::map_err_ignore)]

use std::process::Command;

/// Crates that must never appear in the normal dependency closure.
const FORBIDDEN: &[&str] = &[
    // Parser / compiler implementation.
    "perl-parser",
    "perl-parser-core",
    "perl-lexer",
    "perl-ast",
    "perl-semantic-analyzer",
    "perl-semantic-facts",
    // ProjectModel/workspace runtime.
    "perl-workspace",
    "perl-workspace-core",
    // LSP/DAP/editor/runtime.
    "lsp-types",
    "tokio",
    "tower-lsp",
    "perl-lsp-rs",
    "perl-lsp-rs-core",
    "perllsp",
    "perl-dap",
    // Filesystem walking, Git/process execution, RIPR production logic, or
    // test execution layers.
    "walkdir",
    "ignore",
    "git2",
    "perl-subprocess-runtime",
    "perl-ripr-facts",
    "perl-core-test-runner",
    "perl-test-facts",
    "perl-release-readiness",
];

/// The complete reviewed normal dependency closure.
const PERMITTED: &[&str] = &[
    "perl-ripr-facts-wire",
    "perl-source-identity",
    // serde / serde_json
    "serde",
    "serde_core",
    "serde_derive",
    "serde_json",
    "itoa",
    "memchr",
    // schemars
    "schemars",
    "schemars_derive",
    "serde_derive_internals",
    "ref-cast",
    "ref-cast-impl",
    "dyn-clone",
    "zmij",
    // source identity digest support
    "sha2",
    "block-buffer",
    "cfg-if",
    "const-oid",
    "cpufeatures",
    // cpufeatures selects libc on aarch64 Linux.
    "libc",
    "crypto-common",
    "digest",
    "hybrid-array",
    "typenum",
    // proc-macro support
    "proc-macro2",
    "quote",
    "syn",
    "unicode-ident",
];

fn dependency_tree() -> String {
    let output = Command::new(env!("CARGO"))
        .args(["tree", "-p", "perl-ripr-facts-wire", "--edges", "normal", "--prefix", "none"])
        .output()
        .unwrap_or_else(|error| {
            panic!("dependency contract is unproven: could not run `cargo tree` ({error})")
        });

    assert!(
        output.status.success(),
        "dependency contract is unproven: `cargo tree` exited with {}. stderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn package_names(tree: &str) -> Vec<&str> {
    let mut names: Vec<&str> = tree
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

#[test]
fn forbidden_runtime_and_product_dependencies_are_absent() {
    let tree = dependency_tree();
    let names = package_names(&tree);
    for forbidden in FORBIDDEN {
        assert!(
            !names.contains(forbidden),
            "perl-ripr-facts-wire must not depend on `{forbidden}`:\n{tree}"
        );
    }
}

#[test]
fn normal_dependency_closure_is_exactly_permitted() {
    let tree = dependency_tree();
    let names = package_names(&tree);
    let unexpected: Vec<&str> =
        names.iter().copied().filter(|name| !PERMITTED.contains(name)).collect();
    assert!(
        unexpected.is_empty(),
        "perl-ripr-facts-wire gained unreviewed dependencies: {unexpected:?}\n{tree}"
    );
    assert!(
        names.contains(&"perl-ripr-facts-wire"),
        "cargo tree output did not contain the crate itself:\n{tree}"
    );
}

#[test]
fn package_names_parses_cargo_tree_output() {
    let sample = "perl-ripr-facts-wire v0.17.0 (/repo/crates/perl-ripr-facts-wire)\n\
                  serde v1.0.0\n\
                  schemars v1.2.3 (*)\n";
    assert_eq!(package_names(sample), vec!["perl-ripr-facts-wire", "schemars", "serde"]);
}
