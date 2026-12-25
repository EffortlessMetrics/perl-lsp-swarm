//! Compare the scheduler with the original single-pass workspace inventory.
use super::super::{Inventory, classify, scan_paths, workspace};
use super::TempRepo;
use color_eyre::eyre::{Result, ensure, eyre};
use std::fs;

fn inventory_at(repo: &TempRepo, workers: usize) -> Result<Inventory> {
    let files = workspace::read(&repo.path);
    Ok(classify(workspace::scan(&repo.path, &files, workers)?))
}

#[test]
fn partitioned_inventory_preserves_both_kinds_of_sites_and_nested_payloads() -> Result<()> {
    let repo = TempRepo::new("partitions")?;
    for root in ["crates/a", "crates/demo", "crates/z", "xtask"] {
        let tests = repo.path.join(root).join("tests");
        fs::create_dir_all(tests.join("support"))?;
        fs::write(
            tests.join("root.rs"),
            r#"
use std::env as tools;
#[path = "support/child.rs"] mod child;
"#,
        )?;
        fs::write(
            tests.join("support/child.rs"),
            r#"
use super::tools;
#[test] fn changes() { unsafe { tools::remove_var("X"); } }
#[test] #[serial] fn guarded() { unsafe { tools::set_var("X", "1"); } }
"#,
        )?;
        fs::write(tests.join("support/payload.rs"), "not valid rust {")?;
    }
    let reference = inventory_at(&repo, 1)?;
    ensure!(
        reference.0.len() == 4 && reference.1.len() == 4,
        "missing inherited sites: {reference:?}"
    );
    for workers in [2, 4] {
        ensure!(
            inventory_at(&repo, workers)? == reference,
            "inventory differs at {workers} workers"
        );
    }
    Ok(())
}

#[test]
fn absolute_module_path_uses_all_roots_and_same_source_bytes() -> Result<()> {
    let repo = TempRepo::new("absolute-link")?;
    fs::create_dir_all(repo.path.join("xtask"))?;
    let target = repo.path.join("xtask/file.rs");
    fs::write(
        &target,
        r#"
use super::tools;
#[test] fn inherited() { unsafe { tools::remove_var("A"); } }
"#,
    )?;
    repo.write_test(&format!(
        "mod inner {{ use std::env as tools; #[path = {target:?}] mod linked; }}"
    ))?;
    let files = workspace::read(&repo.path);
    let reference = classify(scan_paths(&repo.path, &files)?);
    ensure!(
        matches!(reference.0.as_slice(), [s] if s.path=="xtask/file.rs"&&s.test_function=="inherited"&&s.signals==["env_remove"]),
        "expected the inherited mutation: {reference:?}"
    );
    fs::write(&target, "")?;
    let observed = classify(workspace::scan(&repo.path, &files, 4)?);
    ensure!(observed == reference, "lost the parent or reopened the module");
    ensure!(inventory_at(&repo, 4)?.0.is_empty(), "next scan reused stale bytes");
    Ok(())
}

#[test]
fn top_level_crates_module_inherits_across_directories() -> Result<()> {
    let repo = TempRepo::new("root-module")?;
    fs::write(repo.path.join("crates/root.rs"), "use std::env as tools; mod demo;")?;
    fs::write(
        repo.path.join("crates/demo/mod.rs"),
        r#"
use super::*;
#[test] fn from_root() { unsafe { tools::set_var("A","B"); } }
"#,
    )?;
    let sites = inventory_at(&repo, 4)?;
    ensure!(
        sites == inventory_at(&repo, 1)?
            && matches!(sites.0.as_slice(),[s] if s.test_function=="from_root"),
        "missing cross-directory alias: {sites:?}"
    );
    Ok(())
}

#[test]
fn first_source_error_does_not_depend_on_file_size_or_completion_order() -> Result<()> {
    let repo = TempRepo::new("first-error")?;
    repo.write_test("fn broken(")?;
    fs::create_dir_all(repo.path.join("xtask"))?;
    fs::write(
        repo.path.join("xtask/earlier_in_worker_order.rs"),
        "//".repeat(512) + "\nfn another() {",
    )?;
    fs::write(repo.path.join("xtask/invalid.rs"), [0xff])?;
    let first = |n| {
        inventory_at(&repo, n)
            .err()
            .map(|error| error.to_string())
            .ok_or_else(|| eyre!("malformed workspace accepted"))
    };
    let expected = first(1)?;
    ensure!(
        expected.contains("demo.rs")
            && expected.contains("parsing Rust source")
            && first(4)? == expected,
        "wrong first diagnostic: {expected}"
    );
    repo.write_test("")?;
    fs::write(repo.path.join("xtask/earlier_in_worker_order.rs"), "")?;
    let unreadable = first(2)?;
    ensure!(
        unreadable.contains("invalid.rs")
            && unreadable.contains("reading Rust source")
            && unreadable == first(1)?,
        "wrong read diagnostic: {unreadable}"
    );
    Ok(())
}

#[test]
fn parent_components_follow_platform_join_semantics() -> Result<()> {
    let root = if cfg!(windows) {
        std::path::Path::new(r"\\?\C:\workspace")
    } else {
        std::path::Path::new("/workspace")
    };
    let parent = root.join("crates").join("demo").join("tests");
    let target = root.join("xtask").join("shared.rs");
    let resolves = parent.join("../../../xtask/shared.rs") == target;
    let module = r#"use std::env as tools; #[path = "../../../xtask/shared.rs"] mod shared;"#;
    let child =
        r#"use super::tools; #[test] fn from_parent() { unsafe { tools::remove_var("X"); } }"#;
    let files = [
        workspace::Source { path: parent.join("a.rs"), text: Ok(module.to_owned()) },
        workspace::Source { path: target, text: Ok(child.to_owned()) },
    ];
    let baseline = classify(scan_paths(root, &files)?);
    let observed = classify(workspace::scan(root, &files, 4)?);
    ensure!(
        baseline.0.len() == usize::from(resolves) && observed == baseline,
        "relative link changed with partitioning: {baseline:?} vs {observed:?}"
    );
    Ok(())
}

#[test]
fn earlier_parse_error_precedes_a_later_absolute_self_reference() -> Result<()> {
    let repo = TempRepo::new("first-error-before-path")?;
    repo.write_test("fn broken(")?;
    fs::create_dir_all(repo.path.join("xtask"))?;
    let target = repo.path.join("xtask/loop.rs");
    fs::write(&target, format!("#[cfg(any())] #[path = {target:?}] mod again;"))?;
    let first = |workers| {
        inventory_at(&repo, workers)
            .err()
            .map(|error| error.to_string())
            .ok_or_else(|| eyre!("malformed workspace accepted"))
    };
    let expected = first(1)?;
    ensure!(
        expected.contains("demo.rs")
            && expected.contains("parsing Rust source")
            && first(2)? == expected,
        "lost the earlier parse error: {expected}"
    );
    Ok(())
}
