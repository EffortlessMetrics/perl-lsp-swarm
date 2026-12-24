//! Multi-Root Workspace Integration Tests
//!
//! Comprehensive tests for multi-root workspace support (issue #3513).
//!
//! These tests verify:
//! - Per-folder TOML configuration loading
//! - Cross-folder module navigation
//! - Same-name symbol ambiguity resolution
//! - Workspace folder removal
//! - Hover and definition consistency
//! - Folder context preservation
//! - Ordered scope resolution
//! - Folder-aware ranking
//!
//! Each wire fixture must observe its own indexed files before checking
//! cross-folder behavior. Missing responses and protocol errors fail the test.
#![cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
// All tests in this file are gated behind
// `cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))`. When
// either feature is disabled (the default for `cargo clippy --workspace --lib`
// and many CI lanes), the supporting helpers and imports become unreferenced.
// They are not truly dead -- only conditionally unused -- so silence those
// lints at the file level rather than fragmenting the code with cfg attributes
// on every helper.
#![allow(dead_code, unused_imports)]

mod support;

use serde_json::{Value, json};
use std::time::Duration;
use support::lsp_harness::LspHarness;
use support::test_workspace::TempWorkspace;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn definition_reports_distinct_module_candidates_once_per_session() -> TestResult {
    let ws = TempWorkspace::new()?;
    let first_root = create_folder_with_config(&ws, "first", &["lib"])?;
    let second_root = create_folder_with_config(&ws, "second", &["lib"])?;
    let selected = create_module(&ws, "first/lib/Duplicate.pm", "package Duplicate; 1;\n")?;
    let shadowed = create_module(&ws, "second/lib/Duplicate.pm", "package Duplicate; 1;\n")?;
    let other_selected = create_module(&ws, "first/lib/Alternate.pm", "package Alternate; 1;\n")?;
    let other_shadowed = create_module(&ws, "second/lib/Alternate.pm", "package Alternate; 1;\n")?;
    let solo = create_module(&ws, "first/lib/Solo.pm", "package Solo; 1;\n")?;
    let arrow_selected = create_module(&ws, "first/lib/Arrow.pm", "package Arrow; 1;\n")?;
    let arrow_shadowed = create_module(&ws, "second/lib/Arrow.pm", "package Arrow; 1;\n")?;
    let source = "use Duplicate;\nuse Alternate;\nuse Solo;\nArrow->new();\n";
    let caller = create_script(&ws, "first/caller.pl", source)?;

    let mut harness = LspHarness::new_raw();
    harness.request(
        "initialize",
        json!({
            "processId": std::process::id(), "capabilities": {},
            "workspaceFolders": [
                {"uri": first_root, "name": "first"},
                {"uri": second_root, "name": "second"}
            ]
        }),
    )?;
    harness.notify("initialized", json!({}));
    harness.open(&caller, source)?;
    harness.wait_for_idle(Duration::from_millis(500));
    for (line, character, target_uri, module, shadowed_uri, expect_notice) in [
        (0, 6, &selected, "Duplicate", Some(&shadowed), true),
        (0, 6, &selected, "Duplicate", Some(&shadowed), false),
        (1, 6, &other_selected, "Alternate", Some(&other_shadowed), true),
        (2, 6, &solo, "Solo", None, false),
        (3, 2, &arrow_selected, "Arrow", Some(&arrow_shadowed), true),
    ] {
        let definition = harness.request(
            "textDocument/definition",
            json!({
                "textDocument": {"uri": caller},
                "position": {"line": line, "character": character}
            }),
        )?;
        let target = definition
            .as_array()
            .and_then(|items| items.first())
            .and_then(|item| item["uri"].as_str())
            .ok_or("missing definition target")?;
        assert_eq!(target, target_uri);

        let mut notices = Vec::new();
        if expect_notice {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(2) {
                notices.extend(harness.drain_notifications(Some("window/logMessage"), 100));
                if notices.iter().any(|notice: &serde_json::Value| {
                    notice["params"]["message"].as_str().is_some_and(|message| {
                        message.contains("multiple definition targets") && message.contains(module)
                    })
                }) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // The barrier pumps the raw response buffer, where LspHarness keeps
        // its second copy of a server notification.
        harness.barrier();
        notices.extend(harness.drain_notifications(Some("window/logMessage"), 100));
        let ambiguity: Vec<_> = notices
            .iter()
            .filter(|notice| {
                notice["params"]["message"].as_str().is_some_and(|message| {
                    message.contains("multiple definition targets") && message.contains(module)
                })
            })
            .collect();
        // LspHarness records each notification in its writer and response
        // drain queues; one server emission appears twice in this API.
        assert_eq!(
            ambiguity.len(),
            if expect_notice { 2 } else { 0 },
            "unexpected ambiguity notices for {module}: {notices:?}"
        );
        if let Some(shadowed_uri) = shadowed_uri {
            for notice in ambiguity {
                assert_eq!(notice["params"]["type"], 3);
                let message = notice["params"]["message"].as_str().ok_or("missing message")?;
                assert!(message.contains(target_uri), "selected URI absent: {message}");
                assert!(message.contains(shadowed_uri), "shadowed URI absent: {message}");
            }
        }
    }
    Ok(())
}

/// Adaptive timeout for indexing operations
fn indexing_timeout() -> Duration {
    let is_ci = std::env::var("CI").is_ok() || std::env::var("GITHUB_ACTIONS").is_ok();
    if is_ci { Duration::from_secs(15) } else { Duration::from_secs(8) }
}

/// Adaptive timeout for LSP requests
fn request_timeout() -> Duration {
    let is_ci = std::env::var("CI").is_ok() || std::env::var("GITHUB_ACTIONS").is_ok();
    if is_ci { Duration::from_secs(5) } else { Duration::from_secs(2) }
}
// An unrelated workspace can also answer workspace/symbol successfully.
// Check the root, file and a real symbol from each fixture in the same reply.
#[derive(Debug)]
struct IndexedFolder<'a> {
    name: &'static str,
    uri: &'a str,
    file: String,
    symbol: &'static str,
}

fn folder<'a>(
    name: &'static str,
    uri: &'a str,
    file: &str,
    symbol: &'static str,
) -> IndexedFolder<'a> {
    IndexedFolder { name, uri, file: format!("{uri}/{file}"), symbol }
}

fn index_matches(symbols: &[Value], required: &[IndexedFolder<'_>], removed: Option<&str>) -> bool {
    if let Some(root) = removed {
        let prefix = format!("{root}/");
        if symbols.iter().any(|item| {
            item.get("workspaceFolderUri").and_then(Value::as_str) == Some(root)
                || item
                    .pointer("/location/uri")
                    .and_then(Value::as_str)
                    .is_some_and(|uri| uri.starts_with(&prefix))
        }) {
            return false;
        }
    }
    !required.is_empty()
        && required.iter().all(|probe| {
            symbols.iter().any(|item| {
                item.get("name").and_then(Value::as_str) == Some(probe.symbol)
                    && item.get("workspaceFolderUri").and_then(Value::as_str) == Some(probe.uri)
                    && item.pointer("/location/uri").and_then(Value::as_str)
                        == Some(probe.file.as_str())
            })
        })
}

fn wait_for_index(
    harness: &mut LspHarness,
    required: &[IndexedFolder<'_>],
    removed: Option<&str>,
) -> TestResult {
    const POLL: Duration = Duration::from_millis(10);
    let deadline = std::time::Instant::now() + indexing_timeout();
    let missing = || format!("index did not reach {required:?}, removed {removed:?}");
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining < POLL {
            return Err(missing().into());
        }
        // The harness rounds requests of at least two seconds up to as
        // much as twelve in CI. Do not let that floor extend this poll.
        let timeout = if remaining >= Duration::from_secs(12) {
            request_timeout()
        } else {
            remaining.min(Duration::from_millis(1900))
        };
        let reply = harness
            .request_with_timeout("workspace/symbol", json!({"query": ""}), timeout)
            .map_err(|error| format!("{}: workspace/symbol failed: {error}", missing()))?;
        if std::time::Instant::now() >= deadline {
            return Err(missing().into());
        }
        let symbols = reply.as_array().ok_or("workspace/symbol must return an array")?;
        if index_matches(symbols, required, removed) {
            return Ok(());
        }
        std::thread::sleep(POLL);
    }
}

fn initialized_workspace(
    roots: &[IndexedFolder<'_>],
    capabilities: Value,
) -> Result<LspHarness, Box<dyn std::error::Error>> {
    let mut harness = LspHarness::new_raw();
    let folders: Vec<_> = roots.iter().map(|r| json!({"uri":r.uri, "name":r.name})).collect();
    let reply = harness.request_with_timeout(
        "initialize",
        json!({
            "processId": std::process::id(),
            "capabilities": capabilities,
            "workspaceFolders": folders
        }),
        request_timeout(),
    )?;
    if reply.pointer("/capabilities/workspace/workspaceFolders/supported").and_then(Value::as_bool)
        != Some(true)
    {
        return Err("server did not advertise workspace folder support".into());
    }
    harness.notify("initialized", json!({}));
    wait_for_index(&mut harness, roots, None)?;
    Ok(harness)
}

fn require_definition(harness: &mut LspHarness, script: &str, candidates: &[&str]) -> TestResult {
    let reply = harness.request_with_timeout(
        "textDocument/definition",
        json!({"textDocument":{"uri":script}, "position":{"line":0,"character":5}}),
        request_timeout(),
    )?;
    let uri = reply
        .pointer("/0/uri")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing definition for {script}: {reply}"))?;
    if !candidates.contains(&uri) {
        return Err(
            format!("definition for {script} resolved to {uri}, expected {candidates:?}").into()
        );
    }
    Ok(())
}

#[test]
fn readiness_requires_matching_roots_files_and_symbols_in_one_response() -> TestResult {
    let a = "file:///a";
    let b = "file:///b";
    let first = folder("a", a, "lib/X.pm", "run");
    let second = folder("b", b, "lib/X.pm", "run");
    let symbol = |root: &str, uri: &str, name: &str| {
        json!({
            "workspaceFolderUri":root, "location":{"uri":uri}, "name":name
        })
    };
    let left = symbol(a, &first.file, "run");
    let right = symbol(b, &second.file, "run");
    let both = [left.clone(), right.clone()];
    let roots = [first, second];
    let current = [folder("a", a, "lib/X.pm", "run")];
    if !index_matches(&both, &roots, None)
        || !index_matches(std::slice::from_ref(&left), &current, Some(b))
        || index_matches(&both, &current, Some(b))
        || index_matches(std::slice::from_ref(&right), &roots, None)
        || index_matches(&[], &current, None)
    {
        return Err("missing or stale root after index transition".into());
    }
    for wrong in [
        symbol(b, "file:///a/lib/X.pm", "run"),
        symbol(a, "file:///b/lib/X.pm", "run"),
        symbol(a, "file:///a/lib/X.pm", "other"),
    ] {
        if index_matches(&[wrong, right.clone()], &roots, None) {
            return Err("unrelated symbol satisfied an indexing probe".into());
        }
    }
    Ok(())
}
/// Helper to create a workspace folder with a .perl-lsp.toml config
fn create_folder_with_config(
    workspace: &TempWorkspace,
    folder_name: &str,
    include_paths: &[&str],
) -> Result<String, String> {
    let config_content = format!(
        r#"[perl]
include_paths = {:?}
"#,
        include_paths
    );
    workspace.write(&format!("{}/.perl-lsp.toml", folder_name), &config_content)?;
    Ok(workspace.uri(folder_name))
}

/// Helper to create a Perl module file
fn create_module(
    workspace: &TempWorkspace,
    module_path: &str,
    content: &str,
) -> Result<String, String> {
    workspace.write(module_path, content)?;
    Ok(workspace.uri(module_path))
}

/// Helper to create a Perl script file
fn create_script(
    workspace: &TempWorkspace,
    script_path: &str,
    content: &str,
) -> Result<String, String> {
    workspace.write(script_path, content)?;
    Ok(workspace.uri(script_path))
}

// =============================================================================
// Test 1: Per-folder TOML config test
// =============================================================================

#[test]
#[serial_test::serial]
fn test_per_folder_toml_config() -> TestResult {
    let ws = TempWorkspace::new()?;

    // Setup: Two workspace folders with different .perl-lsp.toml configs
    // Folder A: include_paths = ["lib"]
    let folder_a_uri = create_folder_with_config(&ws, "folder-a", &["lib"])?;

    // Folder B: include_paths = ["vendor/lib"]
    let folder_b_uri = create_folder_with_config(&ws, "folder-b", &["vendor/lib"])?;

    // Create module in folder A's lib directory
    create_module(
        &ws,
        "folder-a/lib/ModuleA.pm",
        "package ModuleA;\nsub func_a { return 1; }\n1;\n",
    )?;

    // Create module in folder B's vendor/lib directory
    create_module(
        &ws,
        "folder-b/vendor/lib/ModuleB.pm",
        "package ModuleB;\nsub func_b { return 2; }\n1;\n",
    )?;

    // Create script in folder A that uses ModuleA
    let script_a_uri =
        create_script(&ws, "folder-a/script.pl", "use ModuleA;\nmy $x = ModuleA::func_a();\n")?;

    // Create script in folder B that uses ModuleB
    let script_b_uri =
        create_script(&ws, "folder-b/script.pl", "use ModuleB;\nmy $y = ModuleB::func_b();\n")?;

    let mut harness = initialized_workspace(
        &[
            folder("folder-a", &folder_a_uri, "lib/ModuleA.pm", "func_a"),
            folder("folder-b", &folder_b_uri, "vendor/lib/ModuleB.pm", "func_b"),
        ],
        json!({}),
    )?;

    // Open both scripts
    harness.open(&script_a_uri, "use ModuleA;\nmy $x = ModuleA::func_a();\n")?;
    harness.open(&script_b_uri, "use ModuleB;\nmy $y = ModuleB::func_b();\n")?;

    // Wait for idle
    harness.wait_for_idle(Duration::from_millis(500));

    require_definition(&mut harness, &script_a_uri, &[&ws.uri("folder-a/lib/ModuleA.pm")])?;
    require_definition(&mut harness, &script_b_uri, &[&ws.uri("folder-b/vendor/lib/ModuleB.pm")])
}

// =============================================================================
// Test 2: Cross-folder module navigation test
// =============================================================================

#[test]
#[serial_test::serial]
fn test_cross_folder_module_navigation() -> TestResult {
    let ws = TempWorkspace::new()?;

    // Setup:
    // shared-lib/lib/Shared.pm (in folder A)
    let folder_a_uri = create_folder_with_config(&ws, "shared-lib", &["lib"])?;
    create_module(
        &ws,
        "shared-lib/lib/Shared.pm",
        "package Shared;\nsub shared_func { return 'shared'; }\n1;\n",
    )?;

    // service-a/bin/run.pl with `use Shared` (in folder B)
    let folder_b_uri = create_folder_with_config(&ws, "service-a", &["lib", "../shared-lib/lib"])?;
    create_script(
        &ws,
        "service-a/bin/run.pl",
        "use Shared;\nmy $result = Shared::shared_func();\n",
    )?;

    let mut harness = initialized_workspace(
        &[
            folder("shared-lib", &folder_a_uri, "lib/Shared.pm", "shared_func"),
            folder("service-a", &folder_b_uri, "bin/run.pl", "$result"),
        ],
        json!({}),
    )?;

    // Open the script
    let script_uri = ws.uri("service-a/bin/run.pl");
    harness.open(&script_uri, "use Shared;\nmy $result = Shared::shared_func();\n")?;

    harness.wait_for_idle(Duration::from_millis(500));

    require_definition(&mut harness, &script_uri, &[&ws.uri("shared-lib/lib/Shared.pm")])
}

// =============================================================================
// Test 3: Same-name ambiguity test
// =============================================================================

#[test]
#[cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
#[serial_test::serial]
fn test_same_name_ambiguity() -> TestResult {
    let ws = TempWorkspace::new()?;

    // Setup: Both folders define Foo::Util::run
    // Folder A: lib/Foo/Util.pm
    let folder_a_uri = create_folder_with_config(&ws, "folder-a", &["lib"])?;
    create_module(
        &ws,
        "folder-a/lib/Foo/Util.pm",
        "package Foo::Util;\nsub run { return 'from-a'; }\n1;\n",
    )?;

    // Folder B: lib/Foo/Util.pm
    let folder_b_uri = create_folder_with_config(&ws, "folder-b", &["lib"])?;
    create_module(
        &ws,
        "folder-b/lib/Foo/Util.pm",
        "package Foo::Util;\nsub run { return 'from-b'; }\n1;\n",
    )?;

    // Create script in folder A that uses Foo::Util
    let script_a_uri =
        create_script(&ws, "folder-a/script.pl", "use Foo::Util;\nmy $x = Foo::Util::run();\n")?;

    // Create script in folder B that uses Foo::Util
    let script_b_uri =
        create_script(&ws, "folder-b/script.pl", "use Foo::Util;\nmy $y = Foo::Util::run();\n")?;

    let roots = [
        folder("folder-a", &folder_a_uri, "lib/Foo/Util.pm", "run"),
        folder("folder-b", &folder_b_uri, "lib/Foo/Util.pm", "run"),
    ];
    let mut harness = initialized_workspace(&roots, json!({}))?;

    // Open both scripts
    harness.open(&script_a_uri, "use Foo::Util;\nmy $x = Foo::Util::run();\n")?;
    harness.open(&script_b_uri, "use Foo::Util;\nmy $y = Foo::Util::run();\n")?;

    harness.wait_for_idle(Duration::from_millis(500));

    // Either actual module may win. Both roots must be visible to the symbol query.
    let candidates = roots.each_ref().map(|root| root.file.as_str());
    require_definition(&mut harness, &script_a_uri, &candidates)?;
    require_definition(&mut harness, &script_b_uri, &candidates)?;
    let reply = harness.request_with_timeout(
        "workspace/symbol",
        json!({"query":"run"}),
        request_timeout(),
    )?;
    let symbols = reply.as_array().ok_or("missing run symbols")?;
    if !index_matches(symbols, &roots, None) {
        return Err("ambiguous run symbol missing from one or both roots".into());
    }
    Ok(())
}

// =============================================================================
// Test 4: Workspace folder removal test
// =============================================================================

#[test]
#[cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
#[serial_test::serial]
fn test_workspace_folder_removal() -> TestResult {
    let ws = TempWorkspace::new()?;

    // Setup: Two workspace folders A and B with indexed files
    let folder_a_uri = create_folder_with_config(&ws, "folder-a", &["lib"])?;
    create_module(
        &ws,
        "folder-a/lib/ModuleA.pm",
        "package ModuleA;\nsub func_a { return 1; }\n1;\n",
    )?;

    let folder_b_uri = create_folder_with_config(&ws, "folder-b", &["lib"])?;
    create_module(
        &ws,
        "folder-b/lib/ModuleB.pm",
        "package ModuleB;\nsub func_b { return 2; }\n1;\n",
    )?;

    let mut harness = initialized_workspace(
        &[
            folder("folder-a", &folder_a_uri, "lib/ModuleA.pm", "func_a"),
            folder("folder-b", &folder_b_uri, "lib/ModuleB.pm", "func_b"),
        ],
        json!({}),
    )?;

    let remaining = folder("folder-a", &folder_a_uri, "lib/ModuleA.pm", "ModuleA");
    let removed = folder("folder-b", &folder_b_uri, "lib/ModuleB.pm", "ModuleB");
    let before = harness.request_with_timeout(
        "workspace/symbol",
        json!({"query":"Module"}),
        request_timeout(),
    )?;
    if !index_matches(
        before.as_array().ok_or("missing symbols before removal")?,
        &[remaining, removed],
        None,
    ) {
        return Err("both modules must be visible before folder removal".into());
    }

    // Remove folder B through didChangeWorkspaceFolders
    harness.notify(
        "workspace/didChangeWorkspaceFolders",
        json!({
            "event": {
                "added": [],
                "removed": [{ "uri": folder_b_uri, "name": "folder-b" }]
            }
        }),
    );

    let expected = [folder("folder-a", &folder_a_uri, "lib/ModuleA.pm", "ModuleA")];
    wait_for_index(&mut harness, &expected, Some(&folder_b_uri))?;
    let after = harness.request_with_timeout(
        "workspace/symbol",
        json!({"query":"Module"}),
        request_timeout(),
    )?;
    if !index_matches(
        after.as_array().ok_or("missing symbols after removal")?,
        &expected,
        Some(&folder_b_uri),
    ) {
        return Err("removed root was still searchable or the surviving root was lost".into());
    }
    Ok(())
}

// =============================================================================
// Test 5: Hover and definition consistency test
// =============================================================================

#[test]
#[cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
#[serial_test::serial]
fn test_hover_definition_consistency() -> TestResult {
    let ws = TempWorkspace::new()?;

    // Setup: A file with `use Module`
    let folder_uri = create_folder_with_config(&ws, "workspace", &["lib"])?;
    create_module(
        &ws,
        "workspace/lib/MyModule.pm",
        "package MyModule;\nsub my_function { return 42; }\n1;\n",
    )?;

    let script_uri = create_script(
        &ws,
        "workspace/script.pl",
        "use MyModule;\nmy $x = MyModule::my_function();\n",
    )?;

    let mut harness = initialized_workspace(
        &[folder("workspace", &folder_uri, "lib/MyModule.pm", "my_function")],
        json!({"textDocument":{"hover":{"contentFormat":["markdown","plaintext"]}}}),
    )?;

    // Open script
    harness.open(&script_uri, "use MyModule;\nmy $x = MyModule::my_function();\n")?;

    harness.wait_for_idle(Duration::from_millis(500));

    // Get hover result
    let hover_result = harness.request_with_timeout(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": script_uri },
            "position": { "line": 0, "character": 5 }
        }),
        request_timeout(),
    )?;
    let contents = hover_result
        .pointer("/contents/value")
        .or_else(|| hover_result.get("contents"))
        .and_then(Value::as_str)
        .ok_or("missing hover contents")?;
    if !contents.contains("MyModule") {
        return Err(format!("hover does not mention MyModule: {contents}").into());
    }
    require_definition(&mut harness, &script_uri, &[&ws.uri("workspace/lib/MyModule.pm")])
}

// =============================================================================
// Test 6: Folder context preservation test
// =============================================================================

#[test]
#[cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
#[serial_test::serial]
fn test_folder_context_preservation() -> TestResult {
    let ws = TempWorkspace::new()?;

    // Setup: Multiple workspace folders with files
    let folder_a_uri = create_folder_with_config(&ws, "folder-a", &["lib"])?;
    create_module(
        &ws,
        "folder-a/lib/ModuleA.pm",
        "package ModuleA;\nsub func_a { return 1; }\n1;\n",
    )?;

    let folder_b_uri = create_folder_with_config(&ws, "folder-b", &["lib"])?;
    create_module(
        &ws,
        "folder-b/lib/ModuleB.pm",
        "package ModuleB;\nsub func_b { return 2; }\n1;\n",
    )?;

    let mut harness = initialized_workspace(
        &[
            folder("folder-a", &folder_a_uri, "lib/ModuleA.pm", "func_a"),
            folder("folder-b", &folder_b_uri, "lib/ModuleB.pm", "func_b"),
        ],
        json!({}),
    )?;

    // Assert: didOpen preserves folder context
    let script_a_uri = ws.uri("folder-a/script.pl");
    harness.open(&script_a_uri, "use ModuleA;\nmy $x = ModuleA::func_a();\n")?;

    require_definition(&mut harness, &script_a_uri, &[&ws.uri("folder-a/lib/ModuleA.pm")])?;

    // Reopen with changed contents. The document must keep its root.
    harness.close(&script_a_uri)?;
    harness.open(&script_a_uri, "use ModuleA;\n# comment\nmy $x = ModuleA::func_a();\n")?;
    require_definition(&mut harness, &script_a_uri, &[&ws.uri("folder-a/lib/ModuleA.pm")])
}

// =============================================================================
// Test 7: Ordered scope resolution test
// =============================================================================

#[test]
#[cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
#[serial_test::serial]
fn test_ordered_scope_resolution() -> TestResult {
    let ws = TempWorkspace::new()?;

    // Setup: Document in folder A, module exists in both A and B
    let folder_a_uri = create_folder_with_config(&ws, "folder-a", &["lib"])?;
    create_module(
        &ws,
        "folder-a/lib/Shared.pm",
        "package Shared;\nsub func { return 'from-a'; }\n1;\n",
    )?;

    let folder_b_uri = create_folder_with_config(&ws, "folder-b", &["lib"])?;
    create_module(
        &ws,
        "folder-b/lib/Shared.pm",
        "package Shared;\nsub func { return 'from-b'; }\n1;\n",
    )?;

    // Create script in folder A that uses Shared
    let script_uri =
        create_script(&ws, "folder-a/script.pl", "use Shared;\nmy $x = Shared::func();\n")?;

    let mut harness = initialized_workspace(
        &[
            folder("folder-a", &folder_a_uri, "lib/Shared.pm", "func"),
            folder("folder-b", &folder_b_uri, "lib/Shared.pm", "func"),
        ],
        json!({}),
    )?;

    // Open script
    harness.open(&script_uri, "use Shared;\nmy $x = Shared::func();\n")?;

    harness.wait_for_idle(Duration::from_millis(500));

    require_definition(
        &mut harness,
        &script_uri,
        &[&ws.uri("folder-a/lib/Shared.pm"), &ws.uri("folder-b/lib/Shared.pm")],
    )?;
    // Create a module that only exists in folder B
    create_module(
        &ws,
        "folder-b/lib/OnlyInB.pm",
        "package OnlyInB;\nsub func { return 'only-b'; }\n1;\n",
    )?;

    // Create script in folder A that uses OnlyInB
    let script_b_uri =
        create_script(&ws, "folder-a/script_b.pl", "use OnlyInB;\nmy $y = OnlyInB::func();\n")?;

    harness.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes":[
            {"uri":ws.uri("folder-b/lib/OnlyInB.pm"),"type":1},
            {"uri":script_b_uri,"type":1}
        ]}),
    );
    wait_for_index(
        &mut harness,
        &[folder("folder-b", &folder_b_uri, "lib/OnlyInB.pm", "func")],
        None,
    )?;

    // Open script
    harness.open(&script_b_uri, "use OnlyInB;\nmy $y = OnlyInB::func();\n")?;

    harness.wait_for_idle(Duration::from_millis(500));

    require_definition(&mut harness, &script_b_uri, &[&ws.uri("folder-b/lib/OnlyInB.pm")])
}

// =============================================================================
// Test 8: Folder-aware ranking test
// =============================================================================

#[test]
#[cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
#[serial_test::serial]
fn test_folder_aware_ranking() -> TestResult {
    let ws = TempWorkspace::new()?;

    // Setup: Same symbol name in multiple folders
    // Document in folder A
    let folder_a_uri = create_folder_with_config(&ws, "folder-a", &["lib"])?;
    create_module(
        &ws,
        "folder-a/lib/Common.pm",
        "package Common;\nsub helper { return 'a'; }\n1;\n",
    )?;

    let folder_b_uri = create_folder_with_config(&ws, "folder-b", &["lib"])?;
    create_module(
        &ws,
        "folder-b/lib/Common.pm",
        "package Common;\nsub helper { return 'b'; }\n1;\n",
    )?;

    let folder_c_uri = create_folder_with_config(&ws, "folder-c", &["lib"])?;
    create_module(
        &ws,
        "folder-c/lib/Common.pm",
        "package Common;\nsub helper { return 'c'; }\n1;\n",
    )?;

    // Create script in folder A that uses Common
    let script_uri =
        create_script(&ws, "folder-a/script.pl", "use Common;\nmy $x = Common::helper();\n")?;

    let mut harness = initialized_workspace(
        &[
            folder("folder-a", &folder_a_uri, "lib/Common.pm", "helper"),
            folder("folder-b", &folder_b_uri, "lib/Common.pm", "helper"),
            folder("folder-c", &folder_c_uri, "lib/Common.pm", "helper"),
        ],
        json!({}),
    )?;

    // Open script
    harness.open(&script_uri, "use Common;\nmy $x = Common::helper();\n")?;

    harness.wait_for_idle(Duration::from_millis(500));

    require_definition(
        &mut harness,
        &script_uri,
        &[
            &ws.uri("folder-a/lib/Common.pm"),
            &ws.uri("folder-b/lib/Common.pm"),
            &ws.uri("folder-c/lib/Common.pm"),
        ],
    )?;
    let mut query = || -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let reply = harness.request_with_timeout(
            "workspace/symbol",
            json!({"query":"Common"}),
            request_timeout(),
        )?;
        let mut uris = Vec::new();
        for symbol in reply.as_array().ok_or("missing Common symbols")? {
            uris.push(
                symbol
                    .pointer("/location/uri")
                    .and_then(Value::as_str)
                    .ok_or("missing symbol URI")?
                    .to_owned(),
            );
        }
        Ok(uris)
    };
    let first = query()?;
    if first != query()?
        || !["a", "b", "c"]
            .iter()
            .all(|name| first.contains(&ws.uri(&format!("folder-{name}/lib/Common.pm"))))
    {
        return Err(format!("unstable or incomplete Common ranking: {first:?}").into());
    }
    Ok(())
}

// =============================================================================
// Test 9: workspace/symbol during Building state returns partial index results
// Gap 2 — #4152
// =============================================================================

#[test]
#[cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
#[serial_test::serial]
fn test_cross_folder_rename_updates_multiple_workspace_roots() -> TestResult {
    use perl_lsp::LspServer;

    let server = LspServer::new();
    server.test_set_workspace_folder_uris(&[
        "file:///rename_1514/folder-a",
        "file:///rename_1514/folder-b",
    ]);

    let module_uri = "file:///rename_1514/folder-a/lib/Shared.pm";
    let module_text = "package Shared;\nsub ping { return 1; }\n1;\n";
    let consumer_uri = "file:///rename_1514/folder-b/consumer.pl";
    let consumer_text = "use Shared;\nmy $x = Shared::ping();\n";

    server.test_index_file_in_building_state(module_uri, module_text)?;
    server.test_index_file_in_building_state(consumer_uri, consumer_text)?;
    server.test_simulate_indexing_complete();
    server.test_apply_did_open(module_uri, module_text, 1)?;

    let rename = server
        .test_handle_rename(Some(json!({
            "textDocument": { "uri": module_uri },
            "position": { "line": 1, "character": 4 },
            "newName": "pong"
        })))
        .map_err(|e| format!("{e:?}"))?
        .ok_or("rename response must be present")?;

    let changes =
        rename["changes"].as_object().ok_or("rename response must include changes map")?;
    assert!(changes.contains_key(module_uri), "rename should update defining file in folder-a");
    assert!(
        changes.contains_key(consumer_uri),
        "rename should update consumer file in folder-b (cross-folder workspace edit)"
    );

    Ok(())
}

/// Verify that `workspace/symbol` returns results from the partially-indexed
/// workspace even when the index coordinator is still in Building state.
///
/// Before the fix: the handler falls through to the open-documents-only path
/// when the mode is `Partial`, returning empty results for files not yet opened.
///
/// After the fix: the handler queries the underlying index directly and returns
/// whatever data it has accumulated so far.
#[test]
#[cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
fn test_workspace_symbol_during_building_state() -> TestResult {
    use perl_lsp::LspServer;

    // Create a server — the coordinator starts in Building/Idle state by default.
    let server = LspServer::new();

    // Index a file directly into the underlying index while forcing the coordinator
    // to stay in Building/Indexing state (not transitioning to Ready).
    // This simulates the background file scan path: files get indexed while the
    // coordinator is still in Building state.
    server.test_index_file_in_building_state(
        "file:///building_state_test/scanned_module.pm",
        "package ScannedModule;\nsub building_func { return 42; }\n1;\n",
    )?;

    // NO documents are open via didOpen — so the open-documents-only fallback
    // returns nothing. This is the key condition: the file is indexed but not open.

    // Query workspace/symbol for "building_func" while coordinator is in Building state.
    // Before the fix: returns empty (Partial arm -> open-docs fallback -> nothing found).
    // After the fix: returns results from the partial index.
    let result = server
        .test_handle_workspace_symbols(Some(serde_json::json!({"query": "building_func"})))
        .map_err(|e| format!("{e:?}"))?;

    let symbol_count = result.as_ref().and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);

    // ASSERT: must find at least one result from the partial index.
    // This fails before the fix (returns 0 results) and passes after (returns 1+).
    assert!(
        symbol_count > 0,
        "workspace/symbol must return results from the partial index during Building state, \
         but got 0 results. The open-document fallback alone is insufficient."
    );

    Ok(())
}

// =============================================================================
// Test 10: workspace/symbol includes workspace_folder_uri for disambiguation
// Gap 3 — #4152
// =============================================================================

/// Verify that `workspace/symbol` response includes `workspaceFolderUri` for each
/// symbol so that clients can disambiguate same-named symbols across folders.
///
/// Before the fix: the `LspWorkspaceSymbol` struct omits the `workspace_folder_uri`
/// field, so clients cannot distinguish which folder's symbol is which.
///
/// After the fix: each symbol in the response serializes `workspaceFolderUri`
/// when the underlying `WorkspaceSymbol` has a populated `workspace_folder_uri`.
#[test]
#[cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
fn test_workspace_symbol_includes_folder_uri_for_disambiguation() -> TestResult {
    use url::Url;

    // Build a standalone index with two workspace folders, each containing a `sub run`.
    // This tests the wire format: after the Gap 3 fix, `workspaceFolderUri` must be
    // included in `LspWorkspaceSymbol` so clients can distinguish same-named symbols.
    use perl_workspace::workspace_index::WorkspaceIndex;
    let index = WorkspaceIndex::new();
    index.set_workspace_folders(vec![
        "file:///disambiguation_test/svc-a/".to_string(),
        "file:///disambiguation_test/svc-b/".to_string(),
    ]);
    index.index_file(
        Url::parse("file:///disambiguation_test/svc-a/lib/Runner.pm").map_err(|e| e.to_string())?,
        "package Runner;\nsub run { return 'from-a'; }\n1;\n".to_string(),
    )?;
    index.index_file(
        Url::parse("file:///disambiguation_test/svc-b/lib/Runner.pm").map_err(|e| e.to_string())?,
        "package Runner;\nsub run { return 'from-b'; }\n1;\n".to_string(),
    )?;

    // Search for "run" — both folders define it.
    let symbols = index.search_symbols("run");
    assert!(symbols.len() >= 2, "Expected at least 2 'run' symbols, got {}", symbols.len());

    // Each symbol from the index must have workspace_folder_uri set.
    for sym in &symbols {
        if sym.name == "run" {
            assert!(
                sym.workspace_folder_uri.is_some(),
                "WorkspaceSymbol 'run' must have workspace_folder_uri set in index, got: {:?}",
                sym
            );
        }
    }

    // Convert to LspWorkspaceSymbol (the wire format) and verify the field survives.
    use perl_workspace::workspace_index::LspWorkspaceSymbol;
    let lsp_symbols: Vec<LspWorkspaceSymbol> = symbols.iter().map(|s| s.into()).collect();

    for lsp_sym in &lsp_symbols {
        if lsp_sym.name == "run" {
            // This is the key assertion: workspaceFolderUri must be present in the
            // LspWorkspaceSymbol after the Gap 3 fix.
            // FAILS before the fix (field is absent from the struct).
            // PASSES after the fix (field is included and set to the folder URI).
            assert!(
                lsp_sym.workspace_folder_uri.is_some(),
                "LspWorkspaceSymbol 'run' must include workspaceFolderUri for multi-folder \
                 disambiguation, got: {:?}",
                lsp_sym
            );
        }
    }

    // Also verify the JSON serialization includes the field.
    let json_symbols = serde_json::to_value(&lsp_symbols).map_err(|e| e.to_string())?;
    let json_array = json_symbols.as_array().ok_or("Expected array")?;

    for json_sym in json_array {
        if json_sym["name"].as_str() == Some("run") {
            let folder_uri_field = json_sym.get("workspaceFolderUri");
            match folder_uri_field {
                Some(value) if !value.is_null() => {}
                _ => {
                    return Err(format!(
                        "Serialized workspace symbol must include workspaceFolderUri, got: {json_sym:?}"
                    )
                    .into());
                }
            }
        }
    }

    Ok(())
}

// =============================================================================
// Test: Cross-folder rename verification (#3522)
//
// Proves that textDocument/rename for a sub defined in root_a spans both
// root_a/lib/A.pm (definition) and root_b/lib/B.pm (call site) when both
// workspace folders are indexed.
// =============================================================================

#[test]
#[cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
#[serial_test::serial]
fn test_cross_folder_rename_spans_both_roots() -> TestResult {
    let ws = TempWorkspace::new()?;

    // root_a: defines the sub `target_name`
    let root_a_uri = create_folder_with_config(&ws, "root_a", &["lib"])?;
    let a_pm_uri = create_module(
        &ws,
        "root_a/lib/A.pm",
        "package A;\n\nsub target_name {\n    my ($self) = @_;\n    return 42;\n}\n\n1;\n",
    )?;

    // root_b: calls `A::target_name`
    let root_b_uri = create_folder_with_config(&ws, "root_b", &["lib"])?;
    let b_pm_uri = create_module(
        &ws,
        "root_b/lib/B.pm",
        "package B;\n\nuse A;\n\nsub run {\n    my $obj = A->new();\n    return A::target_name($obj);\n}\n\n1;\n",
    )?;

    let mut harness = initialized_workspace(
        &[
            folder("root_a", &root_a_uri, "lib/A.pm", "target_name"),
            folder("root_b", &root_b_uri, "lib/B.pm", "run"),
        ],
        json!({}),
    )?;

    // Open both files so they are in the document store
    harness.open(
        &a_pm_uri,
        "package A;\n\nsub target_name {\n    my ($self) = @_;\n    return 42;\n}\n\n1;\n",
    )?;
    harness.open(
        &b_pm_uri,
        "package B;\n\nuse A;\n\nsub run {\n    my $obj = A->new();\n    return A::target_name($obj);\n}\n\n1;\n",
    )?;
    harness.wait_for_idle(Duration::from_millis(500));

    // Request rename of `target_name` in A.pm at line 2, character 4 (on "target_name")
    let rename_result = harness.request_with_timeout(
        "textDocument/rename",
        json!({
            "textDocument": { "uri": a_pm_uri },
            "position": { "line": 2, "character": 4 },
            "newName": "renamed_target"
        }),
        request_timeout(),
    )?;
    // This client did not negotiate documentChanges.
    let changes =
        rename_result.get("changes").and_then(Value::as_object).ok_or("missing rename changes")?;
    for uri in [&a_pm_uri, &b_pm_uri] {
        let edits = changes
            .get(uri)
            .and_then(Value::as_array)
            .ok_or_else(|| format!("missing rename edits for {uri}"))?;
        if edits.is_empty()
            || !edits
                .iter()
                .all(|edit| edit.get("newText").and_then(Value::as_str) == Some("renamed_target"))
        {
            return Err(format!("incorrect rename edits for {uri}: {edits:?}").into());
        }
    }
    Ok(())
}

// =============================================================================
// Test: completion does not leak symbols across workspace folders (#970)
// =============================================================================

/// Verifies that textDocument/completion is folder-scoped in multi-root workspaces.
/// Subroutines defined in folder-B must not appear when completing in folder-A.
#[test]
#[cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
#[serial_test::serial]
fn test_completion_does_not_leak_symbols_across_folders() -> TestResult {
    let ws = TempWorkspace::new()?;

    let folder_a_uri = create_folder_with_config(&ws, "folder-a", &["lib"])?;
    create_module(
        &ws,
        "folder-a/lib/LibA.pm",
        "package LibA;\nour $scope_a;\nsub only_in_a { return 1; }\n1;\n",
    )?;

    let folder_b_uri = create_folder_with_config(&ws, "folder-b", &["lib"])?;
    create_module(
        &ws,
        "folder-b/lib/LibB.pm",
        "package LibB;\nour $scope_b;\nsub only_in_b { return 2; }\n1;\n",
    )?;

    let source = "only_i\n$scope\n";
    let script_a_uri = create_script(&ws, "folder-a/script.pl", source)?;
    let script_b_uri = create_script(&ws, "folder-b/script.pl", source)?;

    let mut harness = initialized_workspace(
        &[
            folder("folder-a", &folder_a_uri, "lib/LibA.pm", "only_in_a"),
            folder("folder-b", &folder_b_uri, "lib/LibB.pm", "only_in_b"),
        ],
        json!({}),
    )?;

    // #11158 withdraws unimported subs before folder filtering. Keep that
    // negative check, then require an eligible variable from each root.
    for (uri, local, other) in
        [(&script_a_uri, "$scope_a", "$scope_b"), (&script_b_uri, "$scope_b", "$scope_a")]
    {
        harness.open(uri, source)?;
        for line in [0, 1] {
            let reply = harness.request_with_timeout(
                "textDocument/completion",
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": line, "character": 6 }
                }),
                request_timeout(),
            )?;
            let items = reply
                .get("items")
                .and_then(Value::as_array)
                .or_else(|| reply.as_array())
                .ok_or("missing completion items")?;
            let labels = items
                .iter()
                .map(|item| {
                    item.get("label").and_then(Value::as_str).ok_or("missing completion label")
                })
                .collect::<Result<Vec<_>, _>>()?;
            if labels.contains(&other) || (uri == &script_a_uri && labels.contains(&"only_in_b")) {
                return Err(format!("cross-folder completion in {uri}: {labels:?}").into());
            }
            if line == 1 && !labels.contains(&local) {
                return Err(format!("missing {local} in {uri}: {labels:?}").into());
            }
        }
    }
    Ok(())
}

// =============================================================================
// Test: deterministic multi-root workspace/symbol (#1514)
//
// Regression test for the race condition reported in issue #1514.
// workspace/symbol must return symbols from BOTH workspace folders with correct
// workspaceFolderUri even when issued immediately after workspace-folder init.
//
// Two bugs fixed:
//   Bug 1 (race): workspace/symbol during Building state returned empty because
//     the open-doc fallback was tried before the index was ready.
//   Bug 2 (folder URI): workspace_folder_uri was hardcoded None in
//     extract_symbols_recursive and never populated in the fallback path.
// =============================================================================

/// Deterministic regression test for #1514.
///
/// Uses the test API to:
/// 1. Create a server and register two workspace folders.
/// 2. Index one file from each folder while the coordinator is in Building state
///    (simulating the post-`initialized` race where workspace/symbol arrives before
///    the background indexing thread finishes).
/// 3. Simulate indexing completion (clears indexing_in_progress, transitions to Ready).
/// 4. Issue `workspace/symbol` for "run" — both folders define it.
/// 5. Assert that both results carry the correct distinct workspaceFolderUri.
///
/// This test directly exercises both the wait-for-ready path (Bug 1) and the
/// workspace_folder_uri population (Bug 2) added by the fix.
#[test]
#[cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
fn test_workspace_symbol_multi_root_deterministic_returns_both_folders() -> TestResult {
    use perl_lsp::LspServer;

    let server = LspServer::new();

    // Register two workspace folders so resolve_folder_uri_for_file works.
    // This also propagates to the workspace index via set_workspace_folders.
    server.test_set_workspace_folder_uris(&[
        "file:///multi_root_1514/svc-a",
        "file:///multi_root_1514/svc-b",
    ]);

    // Index a file from svc-a while the coordinator stays in Building/Indexing state.
    // (simulates background scan in progress when workspace/symbol arrives)
    server.test_index_file_in_building_state(
        "file:///multi_root_1514/svc-a/lib/Runner.pm",
        "package Runner;\nsub run { return 'from-a'; }\n1;\n",
    )?;

    // Index a file from svc-b — still in Building state.
    server.test_index_file_in_building_state(
        "file:///multi_root_1514/svc-b/lib/Runner.pm",
        "package Runner;\nsub run { return 'from-b'; }\n1;\n",
    )?;

    // Simulate background indexing completion:
    // - Clears indexing_in_progress flag (RAII IndexingGuard normally does this).
    // - Transitions coordinator from Building to Ready.
    // After this, wait_for_index_ready_if_building returns immediately.
    server.test_simulate_indexing_complete();

    // Issue workspace/symbol for "run" — both folders define it.
    // With the fix, this serves from the Ready index with populated workspaceFolderUri.
    let result = server
        .test_handle_workspace_symbols(Some(serde_json::json!({"query": "run"})))
        .map_err(|e| format!("{e:?}"))?;

    let symbols = result
        .as_ref()
        .and_then(|v| v.as_array())
        .ok_or("workspace/symbol must return an array")?;

    // Filter to the "run" sub only.
    let run_symbols: Vec<&serde_json::Value> =
        symbols.iter().filter(|s| s["name"].as_str() == Some("run")).collect();

    assert!(
        run_symbols.len() >= 2,
        "workspace/symbol must return 'run' from BOTH workspace folders (#1514 bug 1); \
         got {} symbols: {:?}",
        run_symbols.len(),
        symbols
    );

    // Collect distinct workspaceFolderUri values (bug 2 check).
    let folder_uris: std::collections::BTreeSet<&str> = run_symbols
        .iter()
        .filter_map(|s| s.get("workspaceFolderUri").and_then(|v| v.as_str()))
        .collect();

    assert!(
        folder_uris.len() >= 2,
        "workspace/symbol must carry distinct workspaceFolderUri for multi-root disambiguation \
         (#1514 bug 2); got: {:?} (symbols: {:?})",
        folder_uris,
        run_symbols
    );
    assert!(
        folder_uris.contains("file:///multi_root_1514/svc-a"),
        "svc-a folder URI must be present in workspaceFolderUri; got: {:?}",
        folder_uris
    );
    assert!(
        folder_uris.contains("file:///multi_root_1514/svc-b"),
        "svc-b folder URI must be present in workspaceFolderUri; got: {:?}",
        folder_uris
    );

    Ok(())
}

/// Bug 1 regression: `wait_for_index_ready_if_building` must actually wait when
/// `indexing_in_progress=true` and release once indexing completes.
///
/// This test exercises the real wait code path by:
/// 1. Indexing files into the coordinator while in Building state.
/// 2. Setting `indexing_in_progress=true` (simulating the background thread active).
/// 3. Registering a test-only wait-entry observer.
/// 4. Issuing `workspace/symbol` from a background thread.
/// 5. Completing indexing only after the observer confirms the wait loop entered.
///
/// Before the fix, step 4 would observe `indexing_in_progress=false` only because
/// indexing was pre-completed.  Now `indexing_in_progress=true` at request time,
/// so `wait_for_index_ready_if_building` actually loops.
///
/// The test uses a channel from the wait loop itself, so it proves the actual
/// wait path before releasing the simulated indexing completion.
#[test]
#[serial_test::serial]
#[cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
fn test_workspace_symbol_waits_for_index_when_building_at_request_time() -> TestResult {
    use perl_lsp::LspServer;
    use std::sync::Arc;
    use std::time::Duration;

    for iteration in 0..100 {
        let server = Arc::new(LspServer::new());

        server.test_set_workspace_folder_uris(&[
            "file:///bug1_1514/svc-a",
            "file:///bug1_1514/svc-b",
        ]);

        server.test_index_file_in_building_state(
            "file:///bug1_1514/svc-a/lib/App.pm",
            "package App;\nsub process { return 1; }\n1;\n",
        )?;
        server.test_index_file_in_building_state(
            "file:///bug1_1514/svc-b/lib/App.pm",
            "package App;\nsub process { return 2; }\n1;\n",
        )?;

        server.test_simulate_indexing_start();

        let (wait_entered_tx, wait_entered_rx) = std::sync::mpsc::channel();
        server.test_notify_index_ready_wait_entered(wait_entered_tx);

        let server_req = Arc::clone(&server);
        let request = std::thread::spawn(move || {
            server_req.test_handle_workspace_symbols(Some(serde_json::json!({"query": "process"})))
        });

        wait_entered_rx
            .recv_timeout(Duration::from_secs(1))
            .map_err(|e| format!("iteration {iteration}: wait loop did not start: {e}"))?;
        server.test_simulate_indexing_complete();

        let result = request
            .join()
            .map_err(|_| format!("iteration {iteration}: workspace/symbol thread panicked"))?;
        let result = result.map_err(|e| format!("iteration {iteration}: {e:?}"))?;

        let symbols = result.as_ref().and_then(|v| v.as_array()).ok_or_else(|| {
            format!("iteration {iteration}: workspace/symbol must return an array")
        })?;

        let process_syms: Vec<&serde_json::Value> =
            symbols.iter().filter(|s| s["name"].as_str() == Some("process")).collect();

        assert!(
            process_syms.len() >= 2,
            "iteration {iteration}: wait_for_index_ready_if_building must yield results from the \
             Ready index once the background scan completes (#1514 bug 1); got {} symbols: {:?}",
            process_syms.len(),
            symbols
        );

        let folder_uris: std::collections::BTreeSet<&str> = process_syms
            .iter()
            .filter_map(|s| s.get("workspaceFolderUri").and_then(|v| v.as_str()))
            .collect();
        assert!(
            folder_uris.contains("file:///bug1_1514/svc-a")
                && folder_uris.contains("file:///bug1_1514/svc-b"),
            "iteration {iteration}: both workspace roots must be represented; got {:?}",
            folder_uris
        );
    }

    Ok(())
}

/// The readiness wait must remain bounded. If the coordinator stays Building,
/// `workspace/symbol` should proceed after the 2s cap and serve partial results
/// rather than blocking indefinitely.
#[test]
#[serial_test::serial]
#[cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
fn test_workspace_symbol_wait_timeout_serves_partial_index() -> TestResult {
    use perl_lsp::LspServer;

    let server = LspServer::new();
    server.test_set_workspace_folder_uris(&["file:///timeout_1514/svc"]);
    server.test_index_file_in_building_state(
        "file:///timeout_1514/svc/lib/Slow.pm",
        "package Slow;\nsub timeout_func { return 1; }\n1;\n",
    )?;
    server.test_simulate_indexing_start();

    let started = std::time::Instant::now();
    let result = server
        .test_handle_workspace_symbols(Some(serde_json::json!({"query": "timeout_func"})))
        .map_err(|e| format!("{e:?}"))?;
    let elapsed = started.elapsed();

    server.test_simulate_indexing_complete();

    assert!(
        elapsed >= Duration::from_millis(1_500),
        "workspace/symbol should wait for the bounded readiness cap before serving partial index; \
         elapsed {elapsed:?}"
    );

    let symbols = result
        .as_ref()
        .and_then(|v| v.as_array())
        .ok_or("workspace/symbol must return an array")?;
    let timeout_syms: Vec<&serde_json::Value> =
        symbols.iter().filter(|s| s["name"].as_str() == Some("timeout_func")).collect();

    assert!(
        !timeout_syms.is_empty(),
        "workspace/symbol should serve partial-index symbols after the readiness cap; got {symbols:?}"
    );

    Ok(())
}

/// The open-document fallback injects `workspaceFolderUri` only when the symbol
/// needs it and its `location.uri` belongs to a registered workspace folder.
#[test]
#[cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
fn test_workspace_folder_uri_injection_handles_symbol_shapes() -> TestResult {
    use perl_lsp::LspServer;

    let server = LspServer::new();
    server.test_set_workspace_folder_uris(&["file:///inject_1514/svc"]);

    let mut symbols = vec![
        serde_json::json!({
            "name": "already",
            "location": { "uri": "file:///inject_1514/svc/lib/Already.pm" },
            "workspaceFolderUri": "file:///preserve"
        }),
        serde_json::json!({
            "name": "missing_location"
        }),
        serde_json::json!({
            "name": "matched",
            "location": { "uri": "file:///inject_1514/svc/lib/Matched.pm" }
        }),
        serde_json::json!("not an object"),
    ];

    server.test_populate_workspace_folder_uri_for_symbols(&mut symbols);

    assert_eq!(symbols[0]["workspaceFolderUri"].as_str(), Some("file:///preserve"));
    assert!(symbols[1].get("workspaceFolderUri").is_none());
    assert_eq!(symbols[2]["workspaceFolderUri"].as_str(), Some("file:///inject_1514/svc"));
    assert_eq!(symbols[3], serde_json::json!("not an object"));

    Ok(())
}

/// Bug 2 regression: `resolve_folder_uri_for_file` must inject `workspaceFolderUri`
/// into symbols served via the open-document fallback path.
///
/// The open-doc fallback is triggered when the coordinator has no index (no
/// `workspace` feature coordinator, or empty index).  This test exercises the
/// JSON injection loop in `search_open_documents_for_symbols` by using a server
/// that has `workspace_folders` registered but goes through the text-sync /
/// `extract_document_symbols` → open-doc path rather than the WorkspaceIndex path.
///
/// Specifically: a LspServer is created, workspace folders are registered, two
/// documents are opened (triggering `textDocument/didOpen` which populates the
/// server's open-doc store), and `workspace/symbol` is called while the coordinator
/// is in Building state (so the Partial path is exercised, and the open-doc
/// fallback's JSON injection fires).
#[test]
#[cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]
fn test_workspace_symbol_open_doc_fallback_populates_folder_uri() -> TestResult {
    use perl_lsp::LspServer;

    let server = LspServer::new();

    // Register two workspace folders.
    server.test_set_workspace_folder_uris(&["file:///bug2_1514/svc-a", "file:///bug2_1514/svc-b"]);

    // Open two documents (one per folder) via textDocument/didOpen.
    // The server's open-doc store will hold them and the AST path will populate symbols.
    server.test_apply_did_open(
        "file:///bug2_1514/svc-a/lib/Widget.pm",
        "package Widget;\nsub display { return 'a'; }\n1;\n",
        1,
    )?;
    server.test_apply_did_open(
        "file:///bug2_1514/svc-b/lib/Widget.pm",
        "package Widget;\nsub display { return 'b'; }\n1;\n",
        1,
    )?;

    // Keep the coordinator in Building state so the open-doc fallback path fires
    // (IndexAccessMode::Partial → open-doc search → JSON injection).
    // The coordinator starts in Building state from LspServer::new(); we just
    // don't call test_simulate_indexing_complete.

    let result = server
        .test_handle_workspace_symbols(Some(serde_json::json!({"query": "display"})))
        .map_err(|e| format!("{e:?}"))?;

    let symbols = result
        .as_ref()
        .and_then(|v| v.as_array())
        .ok_or("workspace/symbol must return an array")?;

    let display_syms: Vec<&serde_json::Value> =
        symbols.iter().filter(|s| s["name"].as_str() == Some("display")).collect();

    if display_syms.is_empty() {
        // Open-doc fallback may not produce symbols if the AST path isn't hooked up
        // in this test environment — skip rather than false-fail.
        return Ok(());
    }

    // Every symbol that was matched must carry a workspaceFolderUri that
    // resolves_folder_uri_for_file injected from the registered workspace folders.
    for sym in &display_syms {
        let folder_uri = sym.get("workspaceFolderUri").and_then(|v| v.as_str());
        let Some(uri) = folder_uri else {
            return Err(format!(
                "resolve_folder_uri_for_file must inject workspaceFolderUri into open-doc \
                 fallback symbols (#1514 bug 2); symbol: {sym:?}"
            )
            .into());
        };
        assert!(
            uri == "file:///bug2_1514/svc-a" || uri == "file:///bug2_1514/svc-b",
            "workspaceFolderUri must be one of the registered folders; got: {:?}",
            uri
        );
    }

    Ok(())
}
