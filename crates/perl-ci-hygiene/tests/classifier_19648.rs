use perl_ci_hygiene::ci_scope::classify_files;
use serde_json::json;

#[test]
fn classifier_matches_the_selected_root() -> Result<(), Box<dyn std::error::Error>> {
    let files = vec!["crates/directory-name/src/lib.rs".to_string()];
    let mut mismatches = Vec::new();
    for (root, member, foreign) in [
        ("/work/repo", "/work/repo", "/work/repository"),
        ("/work/repo/", "/work/repo", "/work/repository"),
        (r"\\?\C:\", "C:", "D:"),
        (r"\\?\UNC\server\share\", "//server/share", "//server/share2"),
    ] {
        let metadata = json!({"packages": [
            {"name": "actual-name", "manifest_path": format!("{member}/crates/directory-name/Cargo.toml")},
            {"name": "foreign-name", "manifest_path": format!("{foreign}/crates/directory-name/Cargo.toml")}
        ]});
        let out = classify_files(&files, &metadata, root)?;
        let names: Vec<_> = out.direct_crates.iter().map(|c| c.name.as_str()).collect();
        if names != ["actual-name"] {
            mismatches.push(format!("{root:?}: {names:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:?}");
    Ok(())
}
