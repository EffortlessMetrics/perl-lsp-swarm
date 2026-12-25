//! Exact-process proof that `perllsp` answers `perl/binaryIdentity` (#6854).
//!
//! The request below is the shape the VS Code extension sends from
//! `vscode-extension/src/binaryIdentityCommand.ts`. The answer is compared with
//! the binary's own `--identity-json` packet, so the running server cannot
//! report a different identity from the one-shot command.
#![deny(clippy::map_err_ignore)] // Cohort C0 activation (#12598): census-clean on all targets; new findings move the crate to C1.

#[path = "support/real_process.rs"]
mod real_process;

use anyhow::{Context, Result, ensure};
use perllsp::protocol::binary_identity::{BINARY_IDENTITY_METHOD, BinaryIdentityResponseV1};
use real_process::RealProcessClient;
use serde_json::{Value, json};
use std::process::Command;
use std::time::Duration;

const PROCESS_TIMEOUT: Duration = Duration::from_secs(10);

fn expected_extension(version: &str, role: &str) -> Value {
    json!({
        "publisher": "EffortlessMetrics",
        "package_name": "perl-lsp-rs",
        "id": "EffortlessMetrics.perl-lsp-rs",
        "version": version,
        "binary_artifact_role": role,
        "authority_identity": "vsix:EffortlessMetrics.perl-lsp-rs"
    })
}

fn identity_params(version: &str, role: &str) -> Value {
    json!({ "feature_version": 1, "expected_extension": expected_extension(version, role) })
}

fn spawn_initialized() -> Result<RealProcessClient> {
    let mut client = RealProcessClient::spawn_exact()?;
    let response = client.request(
        json!(1),
        "initialize",
        json!({ "processId": null, "rootUri": null, "capabilities": {} }),
        PROCESS_TIMEOUT,
    )?;
    ensure!(response.get("error").is_none(), "initialize failed: {response}");
    client.notify("initialized", json!({}))?;
    Ok(client)
}

/// Request identity and return the raw result, after checking that it decodes
/// as the published contract type.
fn identity(client: &mut RealProcessClient, id: i64, params: Value) -> Result<Value> {
    let response = client.request(json!(id), BINARY_IDENTITY_METHOD, params, PROCESS_TIMEOUT)?;
    ensure!(response.get("error").is_none(), "identity request failed: {response}");
    let result = response.get("result").context("identity response has no result")?.clone();
    serde_json::from_value::<BinaryIdentityResponseV1>(result.clone())
        .context("identity result does not match the contract")?;
    Ok(result)
}

fn error_code(response: &Value) -> Option<i64> {
    response.pointer("/error/code").and_then(Value::as_i64)
}

fn has_reason(result: &Value, reason: &str) -> bool {
    result["reasons"].as_array().is_some_and(|reasons| reasons.contains(&json!(reason)))
}

#[test]
fn running_server_reports_the_same_packet_as_the_identity_command() -> Result<()> {
    let mut client = spawn_initialized()?;
    let output = Command::new(client.candidate_path()).arg("--identity-json").output()?;
    ensure!(output.status.success(), "--identity-json failed: {output:?}");
    let packet: Value = serde_json::from_slice(&output.stdout)?;
    let version = packet
        .pointer("/binary/version")
        .and_then(Value::as_str)
        .context("identity packet has no version")?
        .to_owned();

    let response = identity(&mut client, 2, identity_params(&version, "managed"))?;

    ensure!(response["server"] == packet, "packet differs from --identity-json: {response}");
    ensure!(response.get("dap").is_none(), "must not claim a debug-adapter identity: {response}");
    ensure!(response["redacted"] == json!(true), "must be copy-safe: {response}");
    ensure!(!has_reason(&response, "version_mismatch"), "same version must match: {response}");
    Ok(())
}

#[test]
fn different_extension_version_is_a_mismatch() -> Result<()> {
    let mut client = spawn_initialized()?;

    let response = identity(&mut client, 2, identity_params("0.0.1", "managed"))?;

    ensure!(response["compatibility"] == json!("mismatch"), "expected mismatch: {response}");
    ensure!(has_reason(&response, "version_mismatch"), "expected version reason: {response}");
    Ok(())
}

/// A report is bound to the process that made it: the same process accepts its
/// own ids, and a restarted server calls the old id stale.
#[test]
fn restarted_server_rejects_the_previous_instance_id() -> Result<()> {
    let mut first = spawn_initialized()?;
    let mut params = identity_params("0.0.1", "managed");
    let before = identity(&mut first, 2, params.clone())?;
    params["expected_server_instance_id"] = before["server_instance_id"].clone();

    let same = identity(&mut first, 3, params.clone())?;
    ensure!(same["compatibility"] == json!("mismatch"), "same process must not be stale: {same}");

    let mut second = spawn_initialized()?;
    let after = identity(&mut second, 2, params)?;
    ensure!(after["compatibility"] == json!("stale"), "restart must be stale: {after}");
    ensure!(after["reasons"] == json!(["server_instance_stale"]), "stale reason: {after}");
    Ok(())
}

#[test]
fn unsupported_version_and_malformed_params_fail_without_echoing_input() -> Result<()> {
    let mut client = spawn_initialized()?;

    let mut future = identity_params("0.0.1", "managed");
    future["feature_version"] = json!(2);
    let response = identity(&mut client, 2, future)?;
    ensure!(response["compatibility"] == json!("unsupported"), "future version: {response}");

    for (id, params) in [
        (3, json!(null)),
        (4, json!({ "feature_version": 1 })),
        (5, identity_params("0.0.1", "/home/private/role")),
    ] {
        let response =
            client.request(json!(id), BINARY_IDENTITY_METHOD, params, PROCESS_TIMEOUT)?;
        ensure!(error_code(&response) == Some(-32602), "expected InvalidParams: {response}");
        ensure!(!response.to_string().contains("/home/private"), "echoed input: {response}");
    }

    let response = identity(&mut client, 6, identity_params("0.0.1", "managed"))?;
    ensure!(response["feature_version"] == json!(1), "server must keep answering after bad params");
    Ok(())
}
