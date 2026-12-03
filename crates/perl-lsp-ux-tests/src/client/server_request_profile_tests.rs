//! Inject reverse requests into the same framed router used by the default UxClient.
use super::{
    CapabilityViolation, DefaultServerRequestDelivery, DefaultServerRequestPolicy, FrameRead,
    Inbox, ObservedDefaultServerRequest, read_and_route, read_one_frame, write_framed_to,
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::sync::Mutex;

#[path = "../../../../testdata/ux/server_request_profiles.rs"]
mod profiles;

#[test]
fn server_request_profile_client_exchanges() -> Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    for profile in profiles::PROFILES {
        assert!(seen.insert(profile.id), "duplicate profile {}", profile.id);
        let capabilities: Value = serde_json::from_str(profile.capabilities)?;
        let requests = [
            (
                json!({"jsonrpc":"2.0", "id":7, "method":"workspace/diagnostic/refresh", "params":null}),
                "workspace.diagnostics.refreshSupport",
                profile.diagnostic_refresh,
            ),
            (
                json!({"jsonrpc":"2.0", "id":"7", "method":"client/registerCapability",
                       "params":{"registrations":[profiles::inline_registration()]}}),
                "textDocument.inlineCompletion.dynamicRegistration",
                profile.inline == profiles::Inline::Dynamic,
            ),
            // The outer registration method cannot authorize its second entry.
            (
                json!({"jsonrpc":"2.0", "id":9, "method":"client/registerCapability", "params":{
                    "registrations":[profiles::inline_registration(),
                        {"id":"symbols", "method":"workspace/symbol"}]
                }}),
                if profile.inline == profiles::Inline::Dynamic {
                    "workspace.symbol.dynamicRegistration"
                } else {
                    "textDocument.inlineCompletion.dynamicRegistration"
                },
                false,
            ),
        ];
        let later = json!({"jsonrpc":"2.0", "id":8, "result":"continued"});
        let mut input = Vec::new();
        for (request, _, _) in &requests {
            write_framed_to(&mut input, request)?;
        }
        write_framed_to(&mut input, &later)?;

        let mut reader = input.as_slice();
        let output = Mutex::new(Vec::new());
        let inbox = Inbox::new();
        let observed = Mutex::new(Vec::new());
        let exchanges = Mutex::new(Vec::new());
        let violations = Mutex::new(Vec::new());
        for _ in 0..=requests.len() {
            let routed = read_and_route(
                &mut reader,
                &output,
                &inbox,
                &observed,
                &exchanges,
                &violations,
                Some(&capabilities),
                None,
            )
            .map_err(anyhow::Error::msg)
            .with_context(|| profile.id)?;
            assert!(routed, "{}: premature end of stream", profile.id);
        }
        assert!(reader.is_empty(), "{}: unread input", profile.id);
        let snapshot = inbox.snapshot();
        assert_eq!(snapshot.responses().len(), 1, "{}", profile.id);
        assert_eq!(snapshot.responses()[0].1, later, "{}", profile.id);

        let output = output.into_inner().unwrap_or_else(|e| e.into_inner());
        let mut replies = output.as_slice();
        let exchanges = exchanges.into_inner().unwrap_or_else(|e| e.into_inner());
        assert_eq!(exchanges.len(), requests.len(), "{}", profile.id);
        let mut expected_violations = Vec::new();
        for ((request, capability, permits), exchange) in requests.iter().zip(exchanges) {
            let id = &request["id"];
            let method = request["method"].as_str().context("missing fixture method")?;
            let (policy, expected) = if *permits {
                (
                    DefaultServerRequestPolicy::Acknowledged,
                    json!({"jsonrpc":"2.0","id":id,"result":null}),
                )
            } else {
                expected_violations.push(CapabilityViolation {
                    id: id.clone(),
                    method: method.into(),
                    capability: (*capability).into(),
                });
                (
                    DefaultServerRequestPolicy::CapabilityRefused,
                    json!({"jsonrpc":"2.0","id":id,"error":{
                        "code":-32601,"message":format!("Client capability not advertised: {capability} for {method}")
                    }}),
                )
            };
            let FrameRead::Message(response) = read_one_frame(&mut replies) else {
                anyhow::bail!("{}: missing framed response to {request}", profile.id);
            };
            assert_eq!(response, expected, "{} {method}", profile.id);
            assert_eq!(
                exchange,
                ObservedDefaultServerRequest {
                    id: id.clone(),
                    method: method.into(),
                    params: request["params"].clone(),
                    policy,
                    response,
                    delivery: DefaultServerRequestDelivery::Sent,
                },
                "{}",
                profile.id
            );
        }
        assert!(replies.is_empty(), "{}: extra response bytes", profile.id);
        assert_eq!(
            violations.into_inner().unwrap_or_else(|e| e.into_inner()),
            expected_violations,
            "{}",
            profile.id
        );
    }
    Ok(())
}
