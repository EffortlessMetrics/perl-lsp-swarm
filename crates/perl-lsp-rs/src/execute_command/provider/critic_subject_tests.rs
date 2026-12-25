//! Regression proof for the unopened native Critic adapter (#19213/#6969).

use super::ExecuteCommandProvider;
use crate::LspServer;
use crate::protocol::{JsonRpcId, JsonRpcRequest};
use parking_lot::Mutex;
use perl_lsp_rs_core::config::ServerConfig;
use perl_lsp_rs_core::tooling::perl_critic::NativeCriticRunCompleteness;
use serde_json::{Value, json};
use std::error::Error;
use std::fs;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;
use tempfile::tempdir;
use url::Url;

fn provider_with_roots(roots: Vec<PathBuf>) -> ExecuteCommandProvider {
    ExecuteCommandProvider::with_workspace_roots(roots)
        .with_accepted_critic_config(ServerConfig::default())
}

#[cfg(unix)]
#[test]
fn deepest_canonical_root_beats_long_parent_alias_in_both_orders() -> Result<(), Box<dyn Error>> {
    let temp = tempdir()?;
    let parent = temp.path().join("p");
    let nested = parent.join("n");
    fs::create_dir_all(&nested)?;
    let file = nested.join("unopened.pl");
    fs::write(&file, "use strict; use warnings;\n")?;
    let parent_alias = temp.path().join("parent_with_a_much_longer_registered_spelling");
    std::os::unix::fs::symlink(&parent, &parent_alias)?;

    // The real parent is shallower, although its registered alias is longer.
    assert_eq!(parent_alias.canonicalize()?, parent.canonicalize()?);
    assert!(parent_alias.as_os_str().len() > nested.as_os_str().len());
    let canonical_file = file.canonicalize()?;
    let expected = nested.to_string_lossy().into_owned();
    for roots in
        [vec![parent_alias.clone(), nested.clone()], vec![nested.clone(), parent_alias.clone()]]
    {
        let state = provider_with_roots(roots).effective_critic_state(&canonical_file);
        assert_eq!(
            state.owning_root(),
            Some(expected.as_str()),
            "a longer alias must not steal a nested folder's accepted subject"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn equal_canonical_roots_keep_the_existing_registered_spelling_tiebreak()
-> Result<(), Box<dyn Error>> {
    let temp = tempdir()?;
    let root = temp.path().join("root");
    fs::create_dir(&root)?;
    let file = root.join("unopened.pl");
    fs::write(&file, "use strict; use warnings;\n")?;
    let short_alias = temp.path().join("a");
    let long_alias = temp.path().join("longer_registered_alias");
    std::os::unix::fs::symlink(&root, &short_alias)?;
    std::os::unix::fs::symlink(&root, &long_alias)?;
    assert_eq!(short_alias.canonicalize()?, long_alias.canonicalize()?);
    assert!(long_alias.as_os_str().len() > short_alias.as_os_str().len());

    let canonical_file = file.canonicalize()?;
    let expected = long_alias.to_string_lossy().into_owned();
    for roots in [
        vec![short_alias.clone(), long_alias.clone()],
        vec![long_alias.clone(), short_alias.clone()],
    ] {
        let state = provider_with_roots(roots).effective_critic_state(&canonical_file);
        assert_eq!(state.owning_root(), Some(expected.as_str()));
    }
    Ok(())
}

#[test]
fn canonical_matching_keeps_registered_identity_and_ignores_unresolvable_roots()
-> Result<(), Box<dyn Error>> {
    let temp = tempdir()?;
    let root = temp.path().join("root");
    fs::create_dir(&root)?;
    let file = root.join("unopened.pl");
    fs::write(&file, "use strict; use warnings;\n")?;
    let registered_root = root.join(".");
    let missing_root = temp.path().join("an_unresolvable_root_with_a_longer_spelling");
    assert!(missing_root.canonicalize().is_err());

    // On Windows, canonical_file has the native extended-length prefix while
    // registered_root does not. This exercises real host paths, not a mock prefix.
    let canonical_file = file.canonicalize()?;
    let expected = registered_root.to_string_lossy().into_owned();
    for roots in [
        vec![missing_root.clone(), registered_root.clone()],
        vec![registered_root.clone(), missing_root.clone()],
    ] {
        let state = provider_with_roots(roots).effective_critic_state(&canonical_file);
        assert_eq!(state.owning_root(), Some(expected.as_str()));
    }
    Ok(())
}

#[test]
fn rootless_outside_and_unresolvable_subjects_keep_global_config() -> Result<(), Box<dyn Error>> {
    let temp = tempdir()?;
    let root = temp.path().join("root");
    fs::create_dir(&root)?;
    let outside = temp.path().join("outside.pl");
    fs::write(&outside, "use strict; use warnings;\n")?;
    let canonical_outside = outside.canonicalize()?;
    for roots in [Vec::new(), vec![root.clone()]] {
        let state = provider_with_roots(roots).effective_critic_state(&canonical_outside);
        assert_eq!(state.owning_root(), None);
    }
    let missing_file = root.join("missing.pl");
    assert!(missing_file.canonicalize().is_err());
    let state = provider_with_roots(vec![root]).effective_critic_state(&missing_file);
    assert_eq!(state.owning_root(), None);
    Ok(())
}

fn request_result(
    server: &LspServer,
    id: i64,
    method: &str,
    params: Value,
) -> Result<Value, Box<dyn Error>> {
    let response = server
        .handle_request(JsonRpcRequest {
            _jsonrpc: "2.0".to_string(),
            id: Some(JsonRpcId::Integer(id)),
            method: method.to_string(),
            params: Some(params),
        })
        .ok_or("a request with an id must return a response")?;
    assert!(response.error.is_none(), "{method} failed: {:?}", response.error);
    response.result.ok_or_else(|| "the request must return a result".into())
}

#[test]
fn dispatcher_attaches_current_accepted_config_for_unopened_critic() -> Result<(), Box<dyn Error>> {
    let temp = tempdir()?;
    let file = temp.path().join("unopened.pl");
    fs::write(&file, "use strict;\nuse warnings;\nmy $c = '1';\neval $c;\n")?;
    let root_uri = Url::from_directory_path(temp.path()).map_err(|()| "invalid root URI")?;
    let file_uri = Url::from_file_path(&file).map_err(|()| "invalid file URI")?;
    let server =
        LspServer::with_io(Box::new(Cursor::new(Vec::<u8>::new())), Box::new(Vec::<u8>::new()));
    request_result(
        &server,
        1,
        "initialize",
        json!({"rootUri": root_uri.as_str(), "capabilities": {}}),
    )?;

    // No didOpen: every request must reach the provider constructed by the
    // real workspace/executeCommand handler, not the in-memory document route.
    // Removing its with_accepted_critic_config attachment must fail the disabled
    // leg even though the raw profile/include/exclude fields still get copied.
    for (id, enabled) in [(2, true), (3, false), (4, true)] {
        server.config.lock().perlcritic_enabled = enabled;
        assert!(server.documents.lock().is_empty());
        let result = request_result(
            &server,
            id,
            "workspace/executeCommand",
            json!({"command": "perl.runCritic", "arguments": [file_uri.as_str()]}),
        )?;
        assert_eq!(result["status"], "success");
        assert_eq!(result["analyzerUsed"], "native");
        let violations = result["violations"].as_array().ok_or("violations must be an array")?;
        assert_eq!(result["violationCount"], violations.len());
        if enabled {
            assert!(
                violations.iter().any(|row| row["policy"] == "PL600"),
                "enabled control must execute the real native service: {result}"
            );
        } else {
            assert!(violations.is_empty(), "disabled live state must reach the service: {result}");
        }
    }
    Ok(())
}

#[derive(Clone, Default)]
struct SharedOutput(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for SharedOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Each registered folder owns the critic policy of its files, in either
/// registration order and whether or not the file is open. A registered folder
/// without a project file must not inherit an unrelated folder's policy.
#[test]
fn nested_folders_use_their_own_critic_policy_in_both_orders() -> Result<(), Box<dyn Error>> {
    const STRICT: &str = "native.testing.require_use_strict";
    const WARNINGS: &str = "native.testing.require_use_warnings";
    const SOURCE: &str = "print \"hello\\n\";\n";
    let temp = tempdir()?;
    let parent = temp.path().join("parent");
    let child = parent.join("child");
    let bare = temp.path().join("bare");
    fs::create_dir_all(&child)?;
    fs::create_dir(&bare)?;
    for (folder, rule) in [(&parent, STRICT), (&child, WARNINGS)] {
        fs::write(folder.join(".perl-lsp.toml"), format!("[critic]\ninclude = [\"{rule}\"]\n"))?;
    }
    for folder in [&parent, &child, &bare] {
        fs::write(folder.join("sample.pl"), SOURCE)?;
    }

    for roots in [[&parent, &child, &bare], [&child, &bare, &parent], [&bare, &parent, &child]] {
        let output = SharedOutput::default();
        let server =
            LspServer::with_io(Box::new(Cursor::new(Vec::<u8>::new())), Box::new(output.clone()));
        let folders = roots
            .iter()
            .map(|root| {
                let uri = Url::from_directory_path(root).map_err(|()| "invalid folder URI")?;
                Ok(json!({"uri": uri.as_str(), "name": root.to_string_lossy()}))
            })
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
        request_result(
            &server,
            1,
            "initialize",
            json!({"rootUri": null, "capabilities": {}, "workspaceFolders": folders}),
        )?;

        let policies = |folder: &PathBuf| -> Result<Vec<String>, Box<dyn Error>> {
            let uri = Url::from_file_path(folder.join("sample.pl")).map_err(|()| "file URI")?;
            let result = request_result(
                &server,
                2,
                "workspace/executeCommand",
                json!({"command": "perl.runCritic", "arguments": [uri.as_str()]}),
            )?;
            assert_eq!(result["status"], "success", "{result}");
            let rows = result["violations"].as_array().ok_or("violations must be an array")?;
            Ok(rows.iter().filter_map(|row| row["policy"].as_str().map(str::to_owned)).collect())
        };

        assert!(server.documents.lock().is_empty());
        // Both routes report these rules under their built-in diagnostic codes.
        assert_eq!(policies(&parent)?, ["PL100"], "unopened parent file, roots {roots:?}");
        assert_eq!(policies(&child)?, ["PL101"], "unopened child file, roots {roots:?}");
        let bare_unopened = policies(&bare)?;
        assert!(
            bare_unopened.iter().any(|policy| policy == "PL100")
                && bare_unopened.iter().any(|policy| policy == "PL101"),
            "a folder with no project file must keep the unfiltered defaults: {bare_unopened:?}"
        );

        // The open-document route resolves the same owner and policy.
        for folder in [&parent, &child] {
            let uri = Url::from_file_path(folder.join("sample.pl")).map_err(|()| "file URI")?;
            server.handle_request(JsonRpcRequest {
                _jsonrpc: "2.0".to_string(),
                id: None,
                method: "textDocument/didOpen".to_string(),
                params: Some(json!({"textDocument": {
                    "uri": uri.as_str(), "languageId": "perl", "version": 1, "text": SOURCE,
                }})),
            });
        }
        assert_eq!(server.documents.lock().len(), 2);
        assert_eq!(policies(&parent)?, ["PL100"], "open parent file, roots {roots:?}");
        assert_eq!(policies(&child)?, ["PL101"], "open child file, roots {roots:?}");

        // Client settings outrank every folder's project file.
        server.handle_request(JsonRpcRequest {
            _jsonrpc: "2.0".to_string(),
            id: None,
            method: "workspace/didChangeConfiguration".to_string(),
            params: Some(json!({"settings": {"perl": {"critic": {"enabled": false}}}})),
        });
        for folder in [&parent, &child, &bare] {
            assert!(policies(folder)?.is_empty(), "client disable must reach {folder:?}");
        }

        let sent = String::from_utf8_lossy(&output.0.lock()).into_owned();
        assert!(
            !sent.contains("conflicting .perl-lsp.toml"),
            "honored per-folder policies must not be reported as ignored: {sent}"
        );
    }
    Ok(())
}

/// Opening a file must not change what the command says about it: the same
/// source yields the same rows, field for field (#6969).
#[test]
fn unopened_and_open_file_report_identical_rows() -> Result<(), Box<dyn Error>> {
    // Rules with a built-in twin, a native-only rule, non-ASCII text before a
    // finding, and text after `__END__`.
    const SOURCE: &str = "my @list = (1);\nif (defined @list) { print 'x'; }\n\
        my $n = '\u{1F600}'; eval \"1\";\nmy $out = `ls`;\nopen(FH, \"<$n\");\n\
        __END__\neval \"2\";\n";
    let temp = tempdir()?;
    let file = temp.path().join("sample.pl");
    fs::write(&file, SOURCE)?;
    let root_uri = Url::from_directory_path(temp.path()).map_err(|()| "invalid root URI")?;
    let uri = Url::from_file_path(&file).map_err(|()| "invalid file URI")?;
    let server =
        LspServer::with_io(Box::new(Cursor::new(Vec::<u8>::new())), Box::new(Vec::<u8>::new()));
    request_result(
        &server,
        1,
        "initialize",
        json!({"rootUri": root_uri.as_str(), "capabilities": {}}),
    )?;
    let run = || {
        request_result(
            &server,
            2,
            "workspace/executeCommand",
            json!({"command": "perl.runCritic", "arguments": [uri.as_str()]}),
        )
    };

    let unopened = run()?;
    server.handle_request(JsonRpcRequest {
        _jsonrpc: "2.0".to_string(),
        id: None,
        method: "textDocument/didOpen".to_string(),
        params: Some(json!({"textDocument": {
            "uri": uri.as_str(), "languageId": "perl", "version": 1, "text": SOURCE,
        }})),
    });
    assert_eq!(server.documents.lock().len(), 1);
    let open = run()?;

    assert_eq!(unopened, open);
    let rows = open["violations"].as_array().ok_or("violations must be an array")?;
    let codes: Vec<_> = rows.iter().filter_map(|row| row["policy"].as_str()).collect();
    for code in ["PL500", "PL600", "PL601"] {
        assert_eq!(codes.iter().filter(|seen| **seen == code).count(), 1, "{code}: {codes:?}");
    }
    assert!(codes.iter().any(|code| code.starts_with("native.")), "{codes:?}");
    Ok(())
}

// These are transport-projection tests. The service seals NativeCriticRun;
// supplying its public completeness enum is not a fabricated service run or
// evidence that a natural producer fixture currently yields Partial.
fn formatted_finding() -> Value {
    json!({
        "policy": "native.security.string_eval",
        "description": "Avoid string eval",
        "explanation": "Use a block eval when possible",
        "severity": 4,
        "line": 4,
        "column": 1,
        "file": "unopened.pl"
    })
}

#[test]
fn complete_projection_preserves_the_command_payload() {
    for violations in [Vec::new(), vec![formatted_finding()]] {
        let result = ExecuteCommandProvider::native_critic_command_result(
            &NativeCriticRunCompleteness::Complete,
            violations.clone(),
        );
        assert_eq!(
            result,
            json!({
                "status": "success",
                "violations": violations,
                "violationCount": violations.len(),
                "analyzerUsed": "native"
            })
        );
    }
}

#[test]
fn disabled_projection_preserves_the_empty_configured_contribution() {
    let result = ExecuteCommandProvider::native_critic_command_result(
        &NativeCriticRunCompleteness::Disabled,
        Vec::new(),
    );
    assert_eq!(
        result,
        json!({
            "status": "success",
            "violations": [],
            "violationCount": 0,
            "analyzerUsed": "native"
        })
    );
}

#[test]
fn partial_projection_keeps_known_findings_and_reports_unresolved_producers() {
    let violations = vec![formatted_finding()];
    let result = ExecuteCommandProvider::native_critic_command_result(
        &NativeCriticRunCompleteness::Partial { unresolved_producer_identities: 2 },
        violations.clone(),
    );
    assert_eq!(result["status"], "partial");
    assert_eq!(result["unresolvedProducerIdentities"], 2);
    assert_eq!(result["violations"], json!(violations));
    assert_eq!(result["violationCount"], 1);
    assert_eq!(result["analyzerUsed"], "native");
    assert!(result["error"].as_str().is_some_and(|error| !error.is_empty()));
}

#[test]
fn empty_partial_projection_cannot_be_reported_as_clean_by_the_command_consumer() {
    let result = ExecuteCommandProvider::native_critic_command_result(
        &NativeCriticRunCompleteness::Partial { unresolved_producer_identities: 1 },
        Vec::new(),
    );
    assert_eq!(result["status"], "partial");
    assert_eq!(result["unresolvedProducerIdentities"], 1);
    assert_eq!(result["violations"], json!([]));
    assert_eq!(result["violationCount"], 0);
    // The existing VS Code command consumer treats a zero-finding response as
    // passed unless status is error or the response has a string error field.
    assert!(result["error"].as_str().is_some_and(|error| !error.is_empty()));
}

#[test]
fn nonpublishable_projection_distinguishes_dispositions_and_withholds_findings() {
    for (completeness, status) in [
        (NativeCriticRunCompleteness::NotReady, "unavailable"),
        (NativeCriticRunCompleteness::Stale, "stale"),
        (NativeCriticRunCompleteness::Cancelled, "cancelled"),
        (NativeCriticRunCompleteness::InstrumentFailure, "error"),
    ] {
        let result = ExecuteCommandProvider::native_critic_command_result(
            &completeness,
            vec![formatted_finding()],
        );
        assert_eq!(result["status"], status, "wrong projection for {completeness:?}");
        assert_eq!(result["violations"], json!([]));
        assert_eq!(result["violationCount"], 0);
        assert_eq!(result["analyzerUsed"], "native");
        assert!(
            result["error"].as_str().is_some_and(|error| !error.is_empty()),
            "{completeness:?} must not look like a clean run to the existing command consumer"
        );
        if completeness == NativeCriticRunCompleteness::Stale {
            assert_eq!(result["staleReason"], "critic evaluation did not complete");
        }
    }
}
