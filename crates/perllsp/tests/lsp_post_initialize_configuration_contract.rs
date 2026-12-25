#![deny(clippy::map_err_ignore)] // Cohort C0 activation (#12598): census-clean on all targets; new findings move the crate to C1.
#[path = "support/real_process.rs"]
mod real_process;

use anyhow::{Context, Result, ensure};
use real_process::RealProcessClient;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

const PROCESS_TIMEOUT: Duration = Duration::from_secs(10);
const ABSENCE_TIMEOUT: Duration = Duration::from_millis(250);

fn file_uri(path: &Path) -> String {
    #[cfg(windows)]
    {
        format!("file:///{}", path.display().to_string().replace('\\', "/"))
    }
    #[cfg(not(windows))]
    {
        format!("file://{}", path.display())
    }
}

fn initialize_request(id: Value, root_uri: &str, configuration: bool) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "processId": null,
            "clientInfo": {
                "name": "post-initialize-configuration-contract",
                "version": "1"
            },
            "rootUri": root_uri,
            "workspaceFolders": [
                {
                    "uri": root_uri,
                    "name": "fixture"
                }
            ],
            "capabilities": {
                "workspace": {
                    "configuration": configuration,
                    "workspaceFolders": true
                }
            },
            "initializationOptions": {
                "perl": {
                    "workspace": {
                        "includePaths": ["lib"],
                        "useSystemInc": false
                    }
                }
            }
        }
    })
}

fn assert_initialize_response(response: &Value, id: &Value) -> Result<()> {
    ensure!(response.get("id") == Some(id), "initialize response used the wrong id: {response}");
    ensure!(response.get("error").is_none(), "initialize returned an error: {response}");
    ensure!(
        response.pointer("/result/capabilities").is_some(),
        "initialize response is missing server capabilities: {response}"
    );
    Ok(())
}

fn respond_to_workspace_configuration(
    client: &mut RealProcessClient,
    request: &Value,
) -> Result<()> {
    let request_id =
        request.get("id").cloned().context("workspace/configuration request missing id")?;
    let items = request
        .pointer("/params/items")
        .and_then(Value::as_array)
        .context("workspace/configuration request missing params.items")?;
    ensure!(
        items.len() == 2,
        "one global item plus one workspace-folder item expected, got {items:?}"
    );
    client.respond(
        request_id,
        json!([
            {"workspace": {"useSystemInc": false}},
            {"workspace": {"includePaths": ["client_lib"]}}
        ]),
    )
}

fn clean_shutdown(client: &mut RealProcessClient) -> Result<()> {
    let response = client.request(json!(900), "shutdown", json!(null), PROCESS_TIMEOUT)?;
    ensure!(response.get("error").is_none(), "shutdown returned an error: {response}");
    ensure!(response.get("result").is_some_and(Value::is_null), "shutdown must return null");
    client.notify("exit", json!(null))?;
    let status = client.wait_for_exit(PROCESS_TIMEOUT)?;
    ensure!(status.success(), "perllsp exited unsuccessfully: {status}");
    client.assert_transport_clean()
}

#[test]
fn workspace_configuration_is_emitted_only_after_initialized() -> Result<()> {
    let workspace = tempfile::tempdir().context("create workspace fixture")?;
    std::fs::create_dir_all(workspace.path().join("lib"))?;
    let root_uri = file_uri(workspace.path());
    let initialize_id = json!(101);
    let initialize = initialize_request(initialize_id.clone(), &root_uri, true);

    let mut client = RealProcessClient::spawn_exact()?;
    client.send_raw_bytes(&RealProcessClient::encode_message(&initialize))?;

    // Retain the initialize response after reading every earlier frame. If the
    // server sent workspace/configuration first, the strict client buffered it
    // and the next lookup returns it immediately.
    client.receive_response_and_retain(&initialize_id, PROCESS_TIMEOUT)?;
    let premature = client.receive_server_request("workspace/configuration", ABSENCE_TIMEOUT);
    ensure!(
        premature.is_err(),
        "workspace/configuration escaped before InitializeResult: {premature:?}"
    );
    let response = client.receive_response(&initialize_id, ABSENCE_TIMEOUT)?;
    assert_initialize_response(&response, &initialize_id)?;

    client.notify("initialized", json!({}))?;
    let configuration =
        client.receive_server_request("workspace/configuration", PROCESS_TIMEOUT)?;
    respond_to_workspace_configuration(&mut client, &configuration)?;

    let duplicate = client.receive_server_request("workspace/configuration", ABSENCE_TIMEOUT);
    ensure!(
        duplicate.is_err(),
        "initial configuration pull must happen exactly once: {duplicate:?}"
    );

    clean_shutdown(&mut client)
}

#[test]
fn client_without_workspace_configuration_support_receives_no_request() -> Result<()> {
    let workspace = tempfile::tempdir().context("create workspace fixture")?;
    let root_uri = file_uri(workspace.path());
    let initialize_id = json!(201);

    let mut client = RealProcessClient::spawn_exact()?;
    let response = client.request(
        initialize_id.clone(),
        "initialize",
        initialize_request(initialize_id.clone(), &root_uri, false)["params"].clone(),
        PROCESS_TIMEOUT,
    )?;
    assert_initialize_response(&response, &initialize_id)?;
    client.notify("initialized", json!({}))?;

    let configuration = client.receive_server_request("workspace/configuration", ABSENCE_TIMEOUT);
    ensure!(
        configuration.is_err(),
        "unsupported client received workspace/configuration: {configuration:?}"
    );

    clean_shutdown(&mut client)
}

#[test]
fn compatibility_initialization_starts_the_deferred_pull_after_initialize_response() -> Result<()> {
    let workspace = tempfile::tempdir().context("create workspace fixture")?;
    let source_path = workspace.path().join("main.pl");
    std::fs::write(&source_path, "use strict;\n")?;
    let root_uri = file_uri(workspace.path());
    let source_uri = file_uri(&source_path);
    let initialize_id = json!(301);
    let initialize = initialize_request(initialize_id.clone(), &root_uri, true);

    let mut client = RealProcessClient::spawn_exact()?;
    client.send_raw_bytes(&RealProcessClient::encode_message(&initialize))?;
    client.receive_response_and_retain(&initialize_id, PROCESS_TIMEOUT)?;
    let premature = client.receive_server_request("workspace/configuration", ABSENCE_TIMEOUT);
    ensure!(
        premature.is_err(),
        "compatibility client saw configuration before initialize response: {premature:?}"
    );
    let response = client.receive_response(&initialize_id, ABSENCE_TIMEOUT)?;
    assert_initialize_response(&response, &initialize_id)?;

    // This client deliberately omits `initialized`. The first later request
    // advances the reviewed compatibility path only after InitializeResult.
    let hover = client.request(
        json!(302),
        "textDocument/hover",
        json!({
            "textDocument": {"uri": source_uri},
            "position": {"line": 0, "character": 1}
        }),
        PROCESS_TIMEOUT,
    )?;
    ensure!(hover.get("error").is_none(), "compatibility hover failed: {hover}");

    let configuration =
        client.receive_server_request("workspace/configuration", PROCESS_TIMEOUT)?;
    respond_to_workspace_configuration(&mut client, &configuration)?;
    let duplicate = client.receive_server_request("workspace/configuration", ABSENCE_TIMEOUT);
    ensure!(
        duplicate.is_err(),
        "compatibility completion emitted duplicate configuration pull: {duplicate:?}"
    );

    clean_shutdown(&mut client)
}

/// A project whose `main.pl` imports one module from each named directory plus
/// one that exists nowhere. None of the directories is a default include path.
struct IncludePathProject {
    root: tempfile::TempDir,
}

impl IncludePathProject {
    fn new(dirs: &[&str]) -> Result<Self> {
        let root = tempfile::tempdir().context("create project fixture")?;
        let mut source = String::from("use strict;\nuse warnings;\nuse NeverThere;\n");
        for dir in dirs {
            let module = module_in(dir);
            std::fs::create_dir_all(root.path().join(dir))?;
            std::fs::write(
                root.path().join(dir).join(format!("{module}.pm")),
                format!("package {module};\nuse strict;\nuse warnings;\n1;\n"),
            )?;
            source.push_str(&format!("use {module};\n"));
        }
        std::fs::write(root.path().join("main.pl"), source)?;
        Ok(Self { root })
    }

    fn uri(&self) -> String {
        file_uri(self.root.path())
    }

    fn source_uri(&self) -> String {
        file_uri(&self.root.path().join("main.pl"))
    }

    fn open(&self, client: &mut RealProcessClient) -> Result<()> {
        let text = std::fs::read_to_string(self.root.path().join("main.pl"))?;
        client.notify(
            "textDocument/didOpen",
            json!({"textDocument": {
                "uri": self.source_uri(), "languageId": "perl", "version": 1, "text": text
            }}),
        )
    }

    /// Wait until exactly the modules in `dirs` are reported missing.
    fn wait_for_missing(
        &self,
        client: &mut RealProcessClient,
        next_id: &mut i32,
        dirs: &[&str],
    ) -> Result<()> {
        let mut expected: Vec<String> = dirs.iter().map(|dir| module_in(dir)).collect();
        // `NeverThere` is always missing, so a report without it is one that a
        // configuration change cancelled, not evidence that modules resolved.
        expected.push("NeverThere".to_string());
        expected.sort();
        self.wait_until(client, next_id, |messages| {
            let mut missing: Vec<&str> = messages
                .iter()
                .filter_map(|message| message.strip_prefix("Module '")?.split_once("' not found"))
                .map(|(module, _)| module)
                .collect();
            missing.sort_unstable();
            missing == expected
        })
    }

    /// Wait until modules are searched for in exactly `roots`, in that order.
    fn wait_for_search_order(
        &self,
        client: &mut RealProcessClient,
        next_id: &mut i32,
        roots: &[std::path::PathBuf],
    ) -> Result<()> {
        let roots: Vec<String> = roots.iter().map(|root| root.display().to_string()).collect();
        let expected = format!("Searched @INC: {}. ", roots.join(", "));
        self.wait_until(client, next_id, |messages| {
            messages.iter().any(|message| message.contains(&expected))
        })
        .with_context(|| format!("expected {expected}"))
    }

    fn wait_until(
        &self,
        client: &mut RealProcessClient,
        next_id: &mut i32,
        matches: impl Fn(&[&str]) -> bool,
    ) -> Result<()> {
        let deadline = std::time::Instant::now() + PROCESS_TIMEOUT;
        loop {
            *next_id += 1;
            let response = client.request(
                json!(*next_id),
                "textDocument/diagnostic",
                json!({"textDocument": {"uri": self.source_uri()}}),
                PROCESS_TIMEOUT,
            )?;
            let messages: Vec<&str> = response
                .pointer("/result/items")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| item["message"].as_str())
                .collect();
            if matches(&messages) {
                return Ok(());
            }
            ensure!(
                std::time::Instant::now() < deadline,
                "configuration never took effect, last report: {messages:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn module_in(dir: &str) -> String {
    format!("Only{}", dir.replace('_', ""))
}

fn start_with_folders(folders: &[&IncludePathProject]) -> Result<(RealProcessClient, Value)> {
    let id = json!(401);
    let mut params = initialize_request(id.clone(), &folders[0].uri(), true)["params"].clone();
    params["workspaceFolders"] =
        folders.iter().map(|folder| json!({"uri": folder.uri(), "name": "fixture"})).collect();
    let mut client = RealProcessClient::spawn_exact()?;
    let response = client.request(id.clone(), "initialize", params, PROCESS_TIMEOUT)?;
    assert_initialize_response(&response, &id)?;
    client.notify("initialized", json!({}))?;
    let pull = client.receive_server_request("workspace/configuration", PROCESS_TIMEOUT)?;
    for folder in folders {
        folder.open(&mut client)?;
    }
    Ok((client, pull))
}

fn include_paths(paths: &[&str]) -> Value {
    json!({"workspace": {"includePaths": paths}})
}

/// VS Code answers each folder's item with the winner of folder > workspace >
/// user, and the unscoped item with the user value alone. A folder searches its
/// own roots first and falls back to the other folders' roots.
#[test]
fn each_folder_uses_its_own_include_paths_and_the_rest_use_the_user_value() -> Result<()> {
    let dirs = ["user_lib", "folder_lib"];
    let own = IncludePathProject::new(&dirs)?;
    let inherits = IncludePathProject::new(&dirs)?;
    let (mut client, pull) = start_with_folders(&[&own, &inherits])?;
    let mut id = 402;

    own.wait_for_missing(&mut client, &mut id, &dirs)?;
    inherits.wait_for_missing(&mut client, &mut id, &dirs)?;

    client.respond(
        pull["id"].clone(),
        json!([include_paths(&["user_lib"]), include_paths(&["folder_lib"]), {}]),
    )?;
    let own_root = own.root.path().join("folder_lib");
    let user_root = inherits.root.path().join("user_lib");
    own.wait_for_search_order(&mut client, &mut id, &[own_root.clone(), user_root.clone()])?;
    inherits.wait_for_search_order(&mut client, &mut id, &[user_root, own_root])?;

    // Removing the setting takes effect on the next pull.
    client.notify("workspace/didChangeConfiguration", json!({"settings": null}))?;
    let pull = client.receive_server_request("workspace/configuration", PROCESS_TIMEOUT)?;
    client.respond(pull["id"].clone(), json!([{}, {}, {}]))?;
    own.wait_for_missing(&mut client, &mut id, &dirs)?;
    inherits.wait_for_missing(&mut client, &mut id, &dirs)?;

    clean_shutdown(&mut client)
}

/// Some editors push their settings and answer the pull that follows with null.
#[test]
fn an_empty_configuration_response_keeps_pushed_include_paths() -> Result<()> {
    let dirs = ["pushed_lib", "pulled_lib"];
    let project = IncludePathProject::new(&dirs)?;
    let (mut client, _superseded) = start_with_folders(&[&project])?;
    let mut id = 402;

    client.notify(
        "workspace/didChangeConfiguration",
        json!({"settings": {"perl": include_paths(&["pushed_lib"])}}),
    )?;
    let pull = client.receive_server_request("workspace/configuration", PROCESS_TIMEOUT)?;
    project.wait_for_missing(&mut client, &mut id, &["pulled_lib"])?;
    client.respond(pull["id"].clone(), json!([null, null]))?;
    // The response is applied before the next request on the same stream is served.
    project.wait_for_missing(&mut client, &mut id, &["pulled_lib"])?;

    // An explicit answer still wins over the pushed value.
    client.notify("workspace/didChangeConfiguration", json!({"settings": null}))?;
    let pull = client.receive_server_request("workspace/configuration", PROCESS_TIMEOUT)?;
    client.respond(pull["id"].clone(), json!([null, include_paths(&["pulled_lib"])]))?;
    project.wait_for_missing(&mut client, &mut id, &["pushed_lib"])?;

    clean_shutdown(&mut client)
}

/// Checked-in folder settings must not reach outside the folder.
#[test]
fn folder_include_paths_outside_the_folder_are_refused() -> Result<()> {
    let outside = IncludePathProject::new(&["stolen_lib"])?;
    let dirs = ["folder_lib"];
    let project = IncludePathProject::new(&dirs)?;
    std::fs::write(
        project.root.path().join("main.pl"),
        "use strict;\nuse warnings;\nuse NeverThere;\nuse Onlyfolderlib;\nuse Onlystolenlib;\n",
    )?;
    let absolute = outside.root.path().join("stolen_lib").display().to_string();
    let name = outside.root.path().file_name().context("fixture name")?.to_string_lossy();
    let escaping = format!("../{name}/stolen_lib");
    let (mut client, pull) = start_with_folders(&[&project])?;
    let mut id = 402;

    client.respond(
        pull["id"].clone(),
        json!([{}, {"workspace": {
            "includePaths": [absolute, escaping, "folder_lib"],
            "externalIncludePaths": [absolute]
        }}]),
    )?;
    project.wait_for_missing(&mut client, &mut id, &["stolen_lib"])?;

    clean_shutdown(&mut client)
}
