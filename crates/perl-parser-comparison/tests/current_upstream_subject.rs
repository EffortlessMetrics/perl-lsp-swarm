#![expect(
    clippy::expect_used,
    reason = "expect_err keeps negative-pin assertions compact in this integration test"
)]
#![deny(clippy::map_err_ignore)] // Cohort C0 activation (#12598): census-clean on all targets; new findings move the crate to C1.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use perl_parser_comparison::{
    CURRENT_UPSTREAM_SUBJECT, CurrentUpstreamAdapter, CurrentUpstreamParseMode,
    SUBJECT_MANIFEST_TOML, validate_exact_package_requirement,
};
use sha2::{Digest, Sha256};
use tree_sitter::{InputEdit, Point};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn exact_subject_manifest_is_one_complete_authority() {
    let subject = &CURRENT_UPSTREAM_SUBJECT;

    assert_eq!(subject.schema_version(), "parser-comparison-subject.v1");
    assert_eq!(subject.subject_role(), "current_upstream_tree_sitter");
    assert_eq!(subject.package_name(), "ts-parser-perl");
    assert_eq!(subject.package_version(), "2.0.3");
    assert_eq!(subject.package_requirement(), "=2.0.3");
    assert_eq!(
        subject.package_checksum(),
        "668b3649f53eeb75113d9a758eaf7c0b92c949a3753ca16a68033933bd228792"
    );
    assert_eq!(subject.upstream_tag(), "v2.0.3");
    assert_eq!(subject.upstream_commit(), "d0a9590e3150543032a3b1703fd082b3f4656e45");
    assert_eq!(subject.tree_sitter_runtime_version(), "0.26.13");
    assert_eq!(subject.tree_sitter_language_version(), "0.1.9");
    assert_eq!(subject.upstream_rust_version(), "undeclared");
    assert_eq!(
        subject.semantic_digest(),
        "sha256:0f26d63e61767396566d6f0c1ab3d4219da10ddfbe454e99cbf5949f104f0aa3"
    );
    assert_eq!(
        subject.semantic_identity(),
        format!("current_upstream_tree_sitter:{}", subject.semantic_digest())
    );
    assert_eq!(subject.refresh_owner(), "#7255");
    assert!(subject.claim_boundary().contains("no consumer migration"));
}

#[test]
fn checked_in_manifest_is_an_exact_generated_projection() {
    assert_eq!(SUBJECT_MANIFEST_TOML, CURRENT_UPSTREAM_SUBJECT.render_toml());
}

#[test]
fn semantic_digest_is_derived_from_canonical_semantic_json() {
    let json = CURRENT_UPSTREAM_SUBJECT.canonical_semantic_json();
    let digest = Sha256::digest(json.as_bytes());
    let computed =
        format!("sha256:{}", digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>());
    assert_eq!(
        computed,
        CURRENT_UPSTREAM_SUBJECT.semantic_digest(),
        "semantic_digest must be the SHA-256 of canonical_semantic_json(); \
         a stale constant means the manifest identity no longer matches its content"
    );
}

#[test]
fn floating_or_compatible_requirements_are_rejected() {
    assert!(validate_exact_package_requirement("=2.0.3").is_ok());

    for requirement in ["2.0.3", "^2.0.3", "~2.0.3", ">=2.0.3", "*"] {
        let error = validate_exact_package_requirement(requirement)
            .expect_err("non-exact requirement must fail");
        assert_eq!(error.expected(), "=2.0.3");
        assert_eq!(error.actual(), requirement);
    }
}

#[test]
fn parses_utf8_and_raw_bytes_as_factual_subject_results() -> Result<(), Box<dyn Error>> {
    let mut adapter = CurrentUpstreamAdapter::new()?;

    let utf8 = adapter.parse_str("my $snowman = \"☃\";\n", None)?;
    assert_eq!(utf8.mode(), CurrentUpstreamParseMode::Fresh);
    assert!(!utf8.root_has_error());
    assert_eq!(utf8.source_len(), "my $snowman = \"☃\";\n".len());
    assert_eq!(utf8.subject(), &CURRENT_UPSTREAM_SUBJECT);
    assert_eq!(utf8.root_byte_range(), 0..utf8.source_len());

    let bytes = adapter.parse_bytes(b"sub answer { return 42; }\n", None)?;
    assert_eq!(bytes.mode(), CurrentUpstreamParseMode::Fresh);
    assert!(!bytes.root_kind().is_empty());
    assert!(bytes.root_named_child_count() > 0);
    assert!(bytes.bounded_root_sexp().as_str().contains("sub"));
    Ok(())
}

#[test]
fn recovery_markers_remain_facts_not_correctness_outcomes() -> Result<(), Box<dyn Error>> {
    let mut adapter = CurrentUpstreamAdapter::new()?;
    let result = adapter.parse_str("my $x = ;\n@@@\n", None)?;

    assert_eq!(result.mode(), CurrentUpstreamParseMode::Fresh);
    assert!(result.root_has_error());
    assert_eq!(result.subject(), &CURRENT_UPSTREAM_SUBJECT);
    Ok(())
}

#[test]
fn reuses_an_edited_old_tree_with_explicit_lifecycle_identity() -> Result<(), Box<dyn Error>> {
    let mut adapter = CurrentUpstreamAdapter::new()?;
    let initial = b"my $x = 1;\n";
    let updated = b"my $x = 10;\n";
    let first = adapter.parse_bytes(initial, None)?;

    let edit = InputEdit {
        start_byte: 9,
        old_end_byte: 9,
        new_end_byte: 10,
        start_position: Point { row: 0, column: 9 },
        old_end_position: Point { row: 0, column: 9 },
        new_end_position: Point { row: 0, column: 10 },
    };
    let second = adapter.parse_edited(first.tree(), &edit, updated)?;

    assert_eq!(first.mode(), CurrentUpstreamParseMode::Fresh);
    assert_eq!(second.mode(), CurrentUpstreamParseMode::EditedOldTree);
    assert_eq!(first.subject(), second.subject());
    assert_eq!(second.source_len(), updated.len());
    assert!(!second.root_has_error());
    Ok(())
}

#[test]
fn caller_supplied_old_tree_is_not_relabelled_fresh() -> Result<(), Box<dyn Error>> {
    let mut adapter = CurrentUpstreamAdapter::new()?;
    let source = b"my $x = 1;\n";
    let first = adapter.parse_bytes(source, None)?;
    let second = adapter.parse_bytes(source, Some(first.tree()))?;

    assert_eq!(second.mode(), CurrentUpstreamParseMode::ReusedOldTree);
    Ok(())
}

#[test]
fn root_projection_is_bounded_and_reports_omissions() -> Result<(), Box<dyn Error>> {
    let mut adapter = CurrentUpstreamAdapter::new()?;
    let source = "my $x = 1;\n".repeat(1_000);
    let result = adapter.parse_str(&source, None)?;
    let projection = result.bounded_root_sexp();

    assert!(projection.as_str().len() <= 4_096);
    assert!(projection.original_bytes() >= projection.as_str().len());
    assert_eq!(projection.omitted_bytes(), projection.original_bytes() - projection.as_str().len());
    assert!(projection.is_truncated());
    Ok(())
}

#[test]
fn exposes_only_the_exact_pinned_query_and_node_type_surfaces() -> Result<(), Box<dyn Error>> {
    let adapter = CurrentUpstreamAdapter::new()?;

    let _highlights = adapter.highlight_query()?;
    let _injections = adapter.injection_query()?;
    assert!(!adapter.node_types().trim().is_empty());
    assert_eq!(adapter.subject(), &CURRENT_UPSTREAM_SUBJECT);
    Ok(())
}

fn manifest_pins_subject(manifest: &toml::Table) -> bool {
    let subject = &CURRENT_UPSTREAM_SUBJECT;
    let Some(dependency) =
        manifest.get("dependencies").and_then(|deps| deps.get(subject.package_name()))
    else {
        return false;
    };
    let package =
        dependency.get("package").and_then(toml::Value::as_str).unwrap_or(subject.package_name());
    package == subject.package_name()
        && dependency.get("version").and_then(toml::Value::as_str)
            == Some(subject.package_requirement())
        && dependency.get("optional").and_then(toml::Value::as_bool) == Some(true)
}

#[test]
fn commented_exact_pin_cannot_mask_a_floating_dependency() -> Result<(), Box<dyn Error>> {
    let subject = &CURRENT_UPSTREAM_SUBJECT;
    let manifest = format!(
        r#"[dependencies]
# ts-parser-perl = {{ version = "{}", optional = true }}
ts-parser-perl = {{ optional = true, version = "^{}" }}
"#,
        subject.package_requirement(),
        subject.package_version()
    );
    assert!(!manifest_pins_subject(&manifest.parse()?));
    Ok(())
}

#[test]
fn manifest_and_lock_bind_the_exact_crates_io_subject() -> Result<(), Box<dyn Error>> {
    let subject = &CURRENT_UPSTREAM_SUBJECT;
    let manifest = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))?;
    assert!(
        manifest_pins_subject(&manifest.parse()?),
        "the active dependency must pin {}",
        subject.package_requirement()
    );

    let lock = fs::read_to_string(workspace_root().join("Cargo.lock"))?.parse::<toml::Table>()?;
    let packages =
        lock.get("package").and_then(toml::Value::as_array).ok_or("missing lockfile packages")?;
    let upstream = unique_package(packages, subject.package_name())?;
    assert_eq!(upstream["version"].as_str(), Some(subject.package_version()));
    assert_eq!(
        upstream["source"].as_str(),
        Some("registry+https://github.com/rust-lang/crates.io-index")
    );
    assert_eq!(upstream["checksum"].as_str(), Some(subject.package_checksum()));

    for (name, version) in [
        ("tree-sitter", subject.tree_sitter_runtime_version()),
        ("tree-sitter-language", subject.tree_sitter_language_version()),
    ] {
        assert_eq!(unique_package(packages, name)?["version"].as_str(), Some(version));
    }
    Ok(())
}

/// Refuse a missing or split resolution before binding any version or checksum.
fn unique_package<'a>(packages: &'a [toml::Value], name: &str) -> Result<&'a toml::Value, String> {
    let mut matches =
        packages.iter().filter(|p| p.get("name").and_then(toml::Value::as_str) == Some(name));
    let package = matches.next().ok_or_else(|| format!("lockfile has no {name} package"))?;
    if matches.next().is_some() {
        return Err(format!("lockfile has multiple {name} packages"));
    }
    Ok(package)
}

#[test]
fn adapter_does_not_reintroduce_a_private_comparison_outcome_model() -> Result<(), Box<dyn Error>> {
    // The adapter module must stay factual: outcome vocabulary hidden in it
    // would recreate a private outcome model beside the shared #8127
    // authority (`evidence` module).
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let adapter = fs::read_to_string(crate_root.join("src/current_upstream.rs"))?;
    for forbidden in [
        "CurrentUpstreamExecutionDisposition",
        "AcceptedClean",
        "AcceptedRecovered",
        "ScoredComparison",
        "Verdict::Correct",
    ] {
        assert!(
            !adapter.contains(forbidden),
            "current-upstream adapter must remain factual: found {forbidden} in src/current_upstream.rs"
        );
    }

    // The crate root legitimately re-exports the shared #8127 evidence model
    // (`pub use evidence::{... ScoredComparison ...}`), so a plain string scan
    // no longer discriminates there. What must not appear in the crate root
    // is a *private definition* of outcome vocabulary: adapter-specific names
    // remain forbidden outright, and the shared vocabulary must arrive only
    // through the evidence-module re-export, never a local `enum`/`struct`
    // definition.
    let root = fs::read_to_string(crate_root.join("src/lib.rs"))?;
    assert!(
        !root.contains("CurrentUpstreamExecutionDisposition"),
        "crate root must not define adapter-private outcome vocabulary"
    );
    for shared in ["SubjectDisposition", "ScoredComparison", "HarnessOutcome"] {
        assert!(
            !root.contains(&format!("enum {shared}"))
                && !root.contains(&format!("struct {shared}")),
            "crate root must not privately define shared outcome vocabulary: {shared}"
        );
    }
    assert!(
        root.contains("pub use evidence::"),
        "crate root must re-export the shared #8127 evidence model, not redefine it"
    );
    Ok(())
}

#[test]
fn native_tree_sitter_style_facade_remains_a_distinct_subject() -> Result<(), Box<dyn Error>> {
    let facade_manifest =
        fs::read_to_string(workspace_root().join("crates/tree-sitter-perl-rs/Cargo.toml"))?;

    // The facade must stay backed by the native parser and must not gain a
    // dependency on either C grammar — neither the exact current-upstream
    // package nor the historical vendored snapshot.
    assert!(
        !facade_manifest.contains("ts-parser-perl"),
        "facade must not depend on the current-upstream C grammar package"
    );
    assert!(
        !facade_manifest.contains("tree-sitter-perl-c"),
        "facade must not depend on the historical vendored C grammar"
    );
    assert!(
        facade_manifest.contains("perl-parser-core"),
        "facade must remain backed by the native perl-parser-core parser"
    );
    Ok(())
}
