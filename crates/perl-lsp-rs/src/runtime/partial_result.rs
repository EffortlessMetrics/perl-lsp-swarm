//! LSP partial-result streaming (`partialResultToken` + `$/progress`).
//!
//! Transport-only helper for standard methods that return JSON arrays. When the
//! client omits `partialResultToken`, the one-shot response is preserved.
//!
//! LSP 3.17 contract honoured here:
//! - once any `$/progress` partial result has been sent, the whole result is
//!   reported through partials and the final response carries an empty result
//!   (`null`);
//! - if no partial was sent, the final response may carry the full result, so a
//!   non-array payload or a first-chunk send failure falls back to one-shot;
//! - a send failure after partials were delivered ends the request with an
//!   error, so the client must not use the incomplete partial set;
//! - a cancellation observed between chunks stops streaming and ends the request
//!   with `RequestCancelled`, for which LSP lets the client keep the partials it
//!   already has, marked as possibly incomplete.

use super::{JsonRpcError, LspServer, Value, json};
use crate::cancellation::GLOBAL_CANCELLATION_REGISTRY;
use crate::protocol::{INTERNAL_ERROR, JsonRpcId, REQUEST_CANCELLED};

/// Rows per `$/progress` notification.
const PARTIAL_RESULT_CHUNK_SIZE: usize = 64;

impl LspServer {
    /// The request's `partialResultToken` (`integer | string`), if any.
    pub(crate) fn partial_result_token_from_params(params: Option<&Value>) -> Option<Value> {
        params
            .and_then(|p| p.get("partialResultToken"))
            .filter(|token| token.is_string() || token.is_i64() || token.is_u64())
            .cloned()
    }

    /// When `partialResultToken` is present and `result` is an array, emit it via
    /// `$/progress` in chunks and return a null final response. Otherwise return
    /// `result` unchanged.
    pub(crate) fn finish_lsp_partial_result_array(
        &self,
        params: Option<&Value>,
        request_id: Option<&Value>,
        result: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        let Some(token) = Self::partial_result_token_from_params(params) else {
            return Ok(result);
        };
        let Some(Value::Array(items)) = result else {
            // Nothing streamable: the final response carries the whole result.
            return Ok(result);
        };
        let typed_id = request_id.and_then(JsonRpcId::from_value);

        for (index, chunk) in items.chunks(PARTIAL_RESULT_CHUNK_SIZE).enumerate() {
            if typed_id.as_ref().is_some_and(request_is_cancelled) {
                return Err(JsonRpcError {
                    code: REQUEST_CANCELLED,
                    message: "Request cancelled while streaming partial results".to_string(),
                    data: None,
                });
            }
            let progress = json!({ "token": token, "value": chunk });
            if let Err(err) = self.notify("$/progress", progress) {
                if index == 0 {
                    tracing::debug!(
                        error = %err,
                        "partial result notify failed before any chunk; returning one-shot result"
                    );
                    return Ok(Some(Value::Array(items)));
                }
                return Err(JsonRpcError {
                    code: INTERNAL_ERROR,
                    message: format!(
                        "partial result stream interrupted after {index} chunk(s): {err}"
                    ),
                    data: None,
                });
            }
        }

        Ok(Some(Value::Null))
    }
}

fn request_is_cancelled(id: &JsonRpcId) -> bool {
    GLOBAL_CANCELLATION_REGISTRY.get_token(id).is_some_and(|token| token.is_cancelled())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cancellation::PerlLspCancellationToken;
    use parking_lot::Mutex;
    use serde_json::json;
    use std::io::Write;
    use std::sync::Arc;

    fn server_with_discarded_output() -> LspServer {
        LspServer::with_output(Arc::new(Mutex::new(
            Box::new(std::io::sink()) as Box<dyn Write + Send>
        )))
    }

    fn rows(count: usize) -> Value {
        Value::Array((0..count).map(|i| json!({ "name": format!("sym{i}"), "kind": 12 })).collect())
    }

    #[test]
    fn without_partial_result_token_preserves_one_shot_response()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = server_with_discarded_output();
        let payload = Some(json!([{ "name": "test", "kind": 12 }]));
        let response = server.finish_lsp_partial_result_array(None, None, payload.clone())?;
        assert_eq!(response, payload);
        Ok(())
    }

    #[test]
    fn non_array_result_with_token_is_returned_unchanged() -> Result<(), Box<dyn std::error::Error>>
    {
        let server = server_with_discarded_output();
        let params = json!({ "partialResultToken": "t" });
        let payload = Some(json!({ "a": 1 }));
        let response =
            server.finish_lsp_partial_result_array(Some(&params), None, payload.clone())?;
        assert_eq!(response, payload);
        Ok(())
    }

    #[test]
    fn numeric_token_is_accepted_and_null_or_object_token_is_not() {
        let numeric = json!({ "partialResultToken": 7 });
        assert_eq!(LspServer::partial_result_token_from_params(Some(&numeric)), Some(json!(7)));
        let null = json!({ "partialResultToken": null });
        assert_eq!(LspServer::partial_result_token_from_params(Some(&null)), None);
        let object = json!({ "partialResultToken": {} });
        assert_eq!(LspServer::partial_result_token_from_params(Some(&object)), None);
    }

    #[test]
    fn first_chunk_send_failure_falls_back_to_one_shot_result()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut server = server_with_discarded_output();
        let live =
            std::mem::replace(&mut server.outbound, crate::runtime::outbound::closed_sender());
        drop(live);
        if let Some(handle) = server.outbound_writer_handle.take() {
            let _ = handle.join();
        }
        let params = json!({ "partialResultToken": "t" });
        let payload = rows(PARTIAL_RESULT_CHUNK_SIZE + 1);
        let response =
            server.finish_lsp_partial_result_array(Some(&params), None, Some(payload.clone()))?;
        assert_eq!(
            response,
            Some(payload),
            "nothing was streamed, so the final response carries every row"
        );
        Ok(())
    }

    #[test]
    fn cancelled_request_stops_streaming_with_request_cancelled()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = server_with_discarded_output();
        let request_id = json!(918_930_001_i64);
        let typed_id = JsonRpcId::from_value(&request_id).ok_or("integer request id converts")?;
        let token = PerlLspCancellationToken::new(typed_id.clone(), "workspace/symbol".to_string());
        assert!(GLOBAL_CANCELLATION_REGISTRY.register_token(token.clone()).is_ok());
        token.cancel();

        let params = json!({ "partialResultToken": "t" });
        let result = server.finish_lsp_partial_result_array(
            Some(&params),
            Some(&request_id),
            Some(rows(PARTIAL_RESULT_CHUNK_SIZE * 2)),
        );
        GLOBAL_CANCELLATION_REGISTRY.remove_request(&typed_id);

        let error = result.err().ok_or("a cancelled request must not complete")?;
        assert_eq!(error.code, REQUEST_CANCELLED);
        Ok(())
    }
}
