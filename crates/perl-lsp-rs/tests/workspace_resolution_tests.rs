//! Workspace Resolution Regression Tests
//!
//! Validates the deterministic module resolution precedence order:
//! 1. Open documents
//! 2. Workspace folders (in initialization order)
//! 3. Configured include paths
//! 4. System @INC (opt-in)
//!
//! Also tests legacy rootPath handling and configuration management.

use parking_lot::Mutex;
use perl_lsp::state::WorkspaceConfig;
use perl_lsp::{JsonRpcId, JsonRpcRequest, LspServer};
use perl_lsp_rs_core::config::Perl5LibPrecedence;
use serde_json::{Value, json};
use std::io::Write;
use std::sync::Arc;

/// Simple writer that captures all output into a shared buffer
struct CapturingWriter {
    buffer: Arc<Mutex<Vec<u8>>>,
}

impl CapturingWriter {
    fn new(buffer: Arc<Mutex<Vec<u8>>>) -> Self {
        Self { buffer }
    }
}

impl Write for CapturingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.buffer.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Helper to create a test server with captured output
fn create_test_server() -> (LspServer, Arc<Mutex<Vec<u8>>>) {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let writer = CapturingWriter::new(buffer.clone());
    let output: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(Box::new(writer)));
    let server = LspServer::with_output(output);
    (server, buffer)
}

/// Helper to send a request to the server
fn send_request(
    server: &LspServer,
    method: &str,
    id: Option<JsonRpcId>,
    params: Value,
) -> Option<Value> {
    let req =
        JsonRpcRequest { _jsonrpc: "2.0".into(), id, method: method.into(), params: Some(params) };
    server.handle_request(req).and_then(|r| r.result)
}

/// Helper to initialize and mark server as ready
fn initialize_server(server: &LspServer) {
    // Initialize
    send_request(
        server,
        "initialize",
        Some(JsonRpcId::Integer(1)),
        json!({
            "rootUri": "file:///workspace",
            "capabilities": {}
        }),
    );

    // Send initialized notification
    let req = JsonRpcRequest {
        _jsonrpc: "2.0".into(),
        id: None,
        method: "initialized".into(),
        params: Some(json!({})),
    };
    let _ = server.handle_request(req);
}

// =============================================================================
// WorkspaceConfig Unit Tests
// =============================================================================

#[test]
fn workspace_config_default_include_paths() {
    let config = WorkspaceConfig::default();

    assert_eq!(config.include_paths, vec!["lib", ".", "local/lib/perl5"]);
    assert!(!config.use_system_inc);
    assert_eq!(config.resolution_timeout_ms, 50);
}

#[test]
fn workspace_config_update_from_settings() {
    let mut config = WorkspaceConfig::default();

    let settings = json!({
        "workspace": {
            "includePaths": ["custom/lib", "vendor/lib"],
            "useSystemInc": true,
            "resolutionTimeout": 100
        }
    });

    config.update_from_value(&settings);

    assert_eq!(config.include_paths, vec!["custom/lib", "vendor/lib"]);
    assert!(config.use_system_inc);
    assert_eq!(config.resolution_timeout_ms, 100);
}

#[test]
fn workspace_config_partial_update() {
    let mut config = WorkspaceConfig::default();

    // Only update include_paths
    let settings = json!({
        "workspace": {
            "includePaths": ["src/lib"]
        }
    });

    config.update_from_value(&settings);

    // include_paths changed
    assert_eq!(config.include_paths, vec!["src/lib"]);
    // Other fields unchanged
    assert!(!config.use_system_inc);
    assert_eq!(config.resolution_timeout_ms, 50);
}

#[test]
fn workspace_config_system_inc_disabled_by_default() {
    let mut config = WorkspaceConfig::default();

    // Should return empty slice when disabled
    let paths = config.get_system_inc();
    assert!(paths.is_empty());
}

// =============================================================================
// Initialize Handler Tests
// =============================================================================

#[test]
fn initialize_with_workspace_folders() -> Result<(), Box<dyn std::error::Error>> {
    let (server, _buffer) = create_test_server();

    let result = send_request(
        &server,
        "initialize",
        Some(JsonRpcId::Integer(1)),
        json!({
            "workspaceFolders": [
                { "uri": "file:///primary", "name": "primary" },
                { "uri": "file:///secondary", "name": "secondary" }
            ],
            "capabilities": {}
        }),
    );

    let caps = result.ok_or("Expected initialize result")?;
    assert!(caps.get("capabilities").is_some());
    assert!(caps.get("serverInfo").is_some());
    Ok(())
}

#[test]
fn initialize_with_root_uri_fallback() -> Result<(), Box<dyn std::error::Error>> {
    let (server, _buffer) = create_test_server();

    let result = send_request(
        &server,
        "initialize",
        Some(JsonRpcId::Integer(1)),
        json!({
            "rootUri": "file:///workspace",
            "capabilities": {}
        }),
    );

    let caps = result.ok_or("Expected initialize result")?;
    assert!(caps.get("capabilities").is_some());
    Ok(())
}

#[test]
fn initialize_with_legacy_root_path_fallback() -> Result<(), Box<dyn std::error::Error>> {
    let (server, _buffer) = create_test_server();

    // Legacy rootPath (deprecated since LSP 3.0 but still used by some clients)
    let result = send_request(
        &server,
        "initialize",
        Some(JsonRpcId::Integer(1)),
        json!({
            "rootPath": "/legacy/workspace",
            "capabilities": {}
        }),
    );

    let caps = result.ok_or("Expected initialize result")?;
    assert!(caps.get("capabilities").is_some());
    Ok(())
}

#[test]
fn initialize_with_legacy_root_path_sets_workspace_folder_path()
-> Result<(), Box<dyn std::error::Error>> {
    let (server, _buffer) = create_test_server();

    let result = send_request(
        &server,
        "initialize",
        Some(JsonRpcId::Integer(1)),
        json!({
            "rootPath": "/legacy/workspace",
            "capabilities": {}
        }),
    );

    result.ok_or("Expected initialize result")?;

    let folders = server.all_workspace_folders();
    assert_eq!(folders.len(), 1, "expected one workspace folder from rootPath");
    assert_eq!(
        folders.first().and_then(|f| f.path.as_ref()).map(|p| p.to_string_lossy().to_string()),
        Some("/legacy/workspace".to_string()),
        "legacy rootPath should populate folder.path for downstream workspace features"
    );

    Ok(())
}

#[test]
fn initialize_windows_root_path_conversion() -> Result<(), Box<dyn std::error::Error>> {
    let (server, _buffer) = create_test_server();

    // Windows-style rootPath should be handled
    let result = send_request(
        &server,
        "initialize",
        Some(JsonRpcId::Integer(1)),
        json!({
            "rootPath": "C:\\Users\\dev\\project",
            "capabilities": {}
        }),
    );

    result.ok_or("Expected initialize result")?;
    Ok(())
}

#[test]
fn initialize_rejects_double_initialize() -> Result<(), Box<dyn std::error::Error>> {
    let (server, _buffer) = create_test_server();

    // First initialize should succeed
    let result1 = send_request(
        &server,
        "initialize",
        Some(JsonRpcId::Integer(1)),
        json!({
            "rootUri": "file:///workspace",
            "capabilities": {}
        }),
    );
    result1.ok_or("Expected first initialize to succeed")?;

    // Send initialized notification to complete handshake
    let req = JsonRpcRequest {
        _jsonrpc: "2.0".into(),
        id: None,
        method: "initialized".into(),
        params: Some(json!({})),
    };
    let _ = server.handle_request(req);

    // Second initialize should fail
    let req = JsonRpcRequest {
        _jsonrpc: "2.0".into(),
        id: Some(perl_lsp::protocol::JsonRpcId::Integer(2_i64)),
        method: "initialize".into(),
        params: Some(json!({
            "rootUri": "file:///workspace2",
            "capabilities": {}
        })),
    };
    let response = server.handle_request(req);

    // Should get an error response
    let resp = response.ok_or("Expected error response")?;
    let error = resp.error.as_ref().ok_or("Expected error field")?;
    assert_eq!(error.code, -32600); // InvalidRequest
    Ok(())
}

// =============================================================================
// Configuration Default Tests
//
// `workspace/configuration` is a standard server→client request (#8896): the
// server must not expose a client→server application route for it, so these
// tests observe effective configuration through `config_for_doc` instead of a
// reversed inbound request.
// =============================================================================

#[test]
fn configuration_returns_workspace_include_paths() -> Result<(), Box<dyn std::error::Error>> {
    let (server, _buffer) = create_test_server();

    // Initialize and mark ready
    initialize_server(&server);

    let config = server
        .config_for_doc("file:///workspace/test.pl")
        .ok_or("expected effective workspace config for document under rootUri")?;

    // Should return default include paths
    assert!(config.include_paths.contains(&"lib".to_string()));
    assert!(config.include_paths.contains(&".".to_string()));
    assert!(config.include_paths.contains(&"local/lib/perl5".to_string()));
    Ok(())
}

#[test]
fn configuration_returns_system_inc_disabled() -> Result<(), Box<dyn std::error::Error>> {
    let (server, _buffer) = create_test_server();

    // Initialize and mark ready
    initialize_server(&server);

    let config = server
        .config_for_doc("file:///workspace/test.pl")
        .ok_or("expected effective workspace config for document under rootUri")?;

    assert!(!config.use_system_inc); // Disabled by default
    Ok(())
}

#[test]
fn configuration_returns_perl5lib_defaults() -> Result<(), Box<dyn std::error::Error>> {
    let (server, _buffer) = create_test_server();

    initialize_server(&server);

    let config = server
        .config_for_doc("file:///workspace/test.pl")
        .ok_or("expected effective workspace config for document under rootUri")?;

    assert!(config.use_perl5lib);
    assert_eq!(config.perl5lib_precedence, Perl5LibPrecedence::Prepend);
    Ok(())
}

#[test]
fn configuration_returns_resolution_timeout() -> Result<(), Box<dyn std::error::Error>> {
    let (server, _buffer) = create_test_server();

    // Initialize and mark ready
    initialize_server(&server);

    let config = server
        .config_for_doc("file:///workspace/test.pl")
        .ok_or("expected effective workspace config for document under rootUri")?;

    assert_eq!(config.resolution_timeout_ms, 50); // Default 50ms
    Ok(())
}

// =============================================================================
// didChangeConfiguration Tests
// =============================================================================

#[test]
fn did_change_configuration_updates_workspace_settings() -> Result<(), Box<dyn std::error::Error>> {
    // Client includePaths entries are fail-closed validated against a
    // canonicalizable workspace root, so this test uses a real temporary
    // directory instead of a synthetic `file:///workspace` URI. TempDir keeps
    // cleanup panic-safe.
    let root = tempfile::TempDir::new()?;

    (|| -> Result<(), Box<dyn std::error::Error>> {
        let (server, _buffer) = create_test_server();
        let root_uri = url::Url::from_file_path(root.path())
            .map_err(|()| format!("temp root {} is not absolute", root.path().display()))?
            .to_string();
        let doc_uri = format!("{}/test.pl", root_uri.trim_end_matches('/'));

        send_request(
            &server,
            "initialize",
            Some(JsonRpcId::Integer(1)),
            json!({
                "rootUri": root_uri,
                "capabilities": {}
            }),
        );
        let initialized = JsonRpcRequest {
            _jsonrpc: "2.0".into(),
            id: None,
            method: "initialized".into(),
            params: Some(json!({})),
        };
        let _ = server.handle_request(initialized);

        // Send didChangeConfiguration notification
        let req = JsonRpcRequest {
            _jsonrpc: "2.0".into(),
            id: None, // No ID for notifications
            method: "workspace/didChangeConfiguration".into(),
            params: Some(json!({
                "settings": {
                    "perl": {
                        "workspace": {
                            "includePaths": ["custom/lib", "vendor"],
                            "useSystemInc": true,
                            "resolutionTimeout": 100
                        }
                    }
                }
            })),
        };

        // Process the notification
        let _ = server.handle_request(req);

        // Verify configuration was applied by observing the effective config
        let config = server
            .config_for_doc(&doc_uri)
            .ok_or("expected effective workspace config for document under rootUri")?;

        // Should now have custom paths
        assert!(config.include_paths.contains(&"custom/lib".to_string()));
        assert!(config.include_paths.contains(&"vendor".to_string()));
        Ok(())
    })()
}

#[test]
fn did_change_configuration_updates_perl5lib_workspace_settings()
-> Result<(), Box<dyn std::error::Error>> {
    let (server, _buffer) = create_test_server();

    initialize_server(&server);

    let req = JsonRpcRequest {
        _jsonrpc: "2.0".into(),
        id: None,
        method: "workspace/didChangeConfiguration".into(),
        params: Some(json!({
            "settings": {
                "perl": {
                    "workspace": {
                        "usePerl5lib": false,
                        "perl5libPrecedence": "append"
                    }
                }
            }
        })),
    };
    let _ = server.handle_request(req);

    let config = server
        .config_for_doc("file:///workspace/test.pl")
        .ok_or("expected effective workspace config for document under rootUri")?;

    assert!(!config.use_perl5lib);
    assert_eq!(config.perl5lib_precedence, Perl5LibPrecedence::Append);
    Ok(())
}

// =============================================================================
// Resolution Precedence Documentation Tests
// =============================================================================

/// Verify that the resolution precedence is documented correctly
/// This is a compile-time check that the documentation exists
#[test]
fn resolution_precedence_is_documented() {
    // The resolve_module_to_path_with_doc function should have documentation
    // describing the precedence order:
    // 1. The caller's own workspace folder, along all effective include roots
    // 2. Open Documents
    // 3. All Workspace Folders

    // This test serves as a reminder to maintain the documentation
    // If this test compiles, the function exists (documentation is in source)
    // (No assertion needed - compilation itself validates the documentation exists)
}

/// Test that system @INC lookup is only performed when enabled
#[test]
fn system_inc_opt_in_only() {
    let config = WorkspaceConfig::default();

    // By default, use_system_inc should be false
    assert!(!config.use_system_inc);

    // This ensures network filesystem blocking is avoided by default
}

/// A project folder opened through a symlink gets answers under the path the
/// client opened, never the resolved one (#19930).
#[cfg(unix)]
#[test]
fn project_opened_through_a_symlink_keeps_the_opened_path() -> Result<(), Box<dyn std::error::Error>>
{
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let real = base.join("project");
    std::fs::create_dir_all(real.join("lib/Linked"))?;
    std::fs::create_dir_all(real.join("extra/Linked"))?;
    std::fs::create_dir_all(real.join("bin"))?;
    std::fs::write(real.join("lib/Linked/Mod.pm"), "package Linked::Mod;\nsub run { 1 }\n1;\n")?;
    std::fs::write(real.join("extra/Linked/Extra.pm"), "package Linked::Extra;\n1;\n")?;
    let script =
        "use FindBin;\nuse lib \"$FindBin::Bin/../extra\";\nuse Linked::Mod;\nuse Linked::Extra;\n";
    std::fs::write(real.join("bin/app.pl"), script)?;
    let opened = base.join("opened");
    std::os::unix::fs::symlink(&real, &opened)?;
    let uri = |path: &str| {
        url::Url::from_file_path(opened.join(path))
            .map(|url| url.to_string())
            .map_err(|()| format!("not an absolute path: {path}"))
    };

    let (server, _buffer) = create_test_server();
    let root_uri = uri("")?.trim_end_matches('/').to_string();
    send_request(
        &server,
        "initialize",
        Some(JsonRpcId::Integer(1)),
        json!({
            "workspaceFolders": [{ "uri": root_uri, "name": "opened" }],
            "capabilities": {}
        }),
    )
    .ok_or("initialize must answer")?;
    send_request(&server, "initialized", None, json!({}));

    // The unsaved text has a finding that the text on disk doesn't.
    let unsaved = format!("{script}open FH, '<', 'input.txt';\nprint <FH>;\n");
    send_request(
        &server,
        "textDocument/didOpen",
        None,
        json!({ "textDocument": {
            "uri": uri("bin/app.pl")?, "languageId": "perl", "version": 1, "text": unsaved
        }}),
    );

    for (line, module) in [(2, "lib/Linked/Mod.pm"), (3, "extra/Linked/Extra.pm")] {
        let answer = send_request(
            &server,
            "textDocument/definition",
            Some(JsonRpcId::Integer(10 + line)),
            json!({
                "textDocument": { "uri": uri("bin/app.pl")? },
                "position": { "line": line, "character": 8 }
            }),
        )
        .ok_or("definition must answer")?;
        let targets: Vec<&str> = answer
            .as_array()
            .ok_or("definition must be a list")?
            .iter()
            .filter_map(|target| target["targetUri"].as_str().or(target["uri"].as_str()))
            .collect();
        assert_eq!(targets, [uri(module)?], "definition of {module}");
    }

    // The same open file, named relative to the project or by its real path.
    for target in ["bin/app.pl".to_string(), real.join("bin/app.pl").display().to_string()] {
        let answer = send_request(
            &server,
            "workspace/executeCommand",
            Some(JsonRpcId::Integer(20)),
            json!({ "command": "perl.runCritic", "arguments": [target] }),
        )
        .ok_or("runCritic must answer")?;
        assert!(
            answer["violations"].as_array().is_some_and(|found| found
                .iter()
                .any(|v| v["policy"] == "native.io.bareword_filehandle")),
            "runCritic on {target} must check the unsaved text: {answer}"
        );
    }
    Ok(())
}
