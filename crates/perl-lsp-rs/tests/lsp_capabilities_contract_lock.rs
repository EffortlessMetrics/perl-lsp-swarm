#![cfg(feature = "lsp-ga-lock")]
use perl_lsp::{JsonRpcRequest, LspServer};
use serde_json::json;

#[test]
fn locked_capabilities_are_conservative() -> Result<(), Box<dyn std::error::Error>> {
    let srv = LspServer::new();
    let init = JsonRpcRequest {
        _jsonrpc: "2.0".into(),
        id: Some(perl_lsp::protocol::JsonRpcId::Integer(1_i64)),
        method: "initialize".into(),
        params: Some(json!({"capabilities":{}})),
    };
    let res = srv.handle_request(init).ok_or("Request handling failed")?;
    let result = res.result.ok_or("missing result field")?;
    let caps = &result["capabilities"];

    // Always-on capabilities
    assert_eq!(caps["positionEncoding"], json!("utf-16"));
    assert!(caps["textDocumentSync"].is_object());
    assert_eq!(caps["hoverProvider"], json!(true));
    assert_eq!(caps["definitionProvider"], json!(true));
    assert_eq!(caps["declarationProvider"], json!(true));
    assert_eq!(caps["referencesProvider"], json!(true));
    assert_eq!(caps["documentSymbolProvider"], json!(true));
    assert_eq!(caps["foldingRangeProvider"], json!(true));

    // ADVERTISED in lock mode (now considered stable)
    for k in [
        "workspaceSymbolProvider",
        "renameProvider",
        "codeActionProvider",
        "semanticTokensProvider",
        "inlayHintProvider",
        "documentLinkProvider",
        "selectionRangeProvider",
        "executeCommandProvider",
        "typeHierarchyProvider",
        "callHierarchyProvider",
    ] {
        let cap_value = caps.get(k).ok_or_else(|| format!("Missing capability: {}", k))?;
        assert!(!cap_value.is_null(), "locked mode SHOULD advertise {} (now stable)", k);
    }

    // The GA-lock profile explicitly enables these providers.
    for key in [
        "typeDefinitionProvider",
        "implementationProvider",
        "linkedEditingRangeProvider",
        "monikerProvider",
        "colorProvider",
        "documentFormattingProvider",
    ] {
        if caps.get(key).and_then(|value| value.as_bool()) != Some(true) {
            return Err(format!("expected {key} to be true in GA lock").into());
        }
    }
    if caps.pointer("/codeLensProvider/resolveProvider").and_then(|v| v.as_bool()) != Some(true) {
        return Err("GA lock must advertise CodeLens resolution".into());
    }

    // #11983 withdrew secondary formatting routes. Inline values stay outside GA lock.
    for key in [
        "documentOnTypeFormattingProvider",
        "documentRangeFormattingProvider",
        "inlineValueProvider",
    ] {
        if caps.get(key).is_some() {
            return Err(format!("unexpected {key} in GA lock").into());
        }
    }
    if caps.pointer("/textDocumentSync/willSaveWaitUntil").and_then(|v| v.as_bool()) != Some(false)
    {
        return Err("GA lock must explicitly disable willSaveWaitUntil".into());
    }

    Ok(())
}
