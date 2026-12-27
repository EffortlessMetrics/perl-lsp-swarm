//! Handler for the `perl/binaryIdentity` custom request (#6854).
//!
//! The client sends the identity it expects of the running server; the server
//! answers with its own embedded build identity and a compatibility verdict.
//! `perl_lsp_rs_core::protocol::binary_identity` owns the payloads, the
//! verdict and the copy-safe projection. This handler only binds them to the
//! running server, so it reads no file, probes no executable and takes no path
//! from the client.
//!
//! The DAP packet is always absent: learning it would mean running another
//! executable, which a read-only identity query must not do.

use super::super::{JsonRpcError, LspServer, Value};
use crate::protocol::{internal_error, invalid_params};
use perl_lsp_rs_core::product_identity::BinaryIdentityPacketV1;
use perl_lsp_rs_core::protocol::binary_identity::{
    BinaryIdentityRequestV1, BinaryIdentityTransportStateV1,
};
use std::sync::atomic::Ordering;

impl LspServer {
    /// Handle the `perl/binaryIdentity` custom request.
    ///
    /// # Errors
    ///
    /// Returns `INVALID_PARAMS` when the params are absent or do not match
    /// `BinaryIdentityRequestV1`. The message is fixed so that it cannot echo
    /// client-supplied values.
    pub(super) fn handle_binary_identity_dispatch(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        let request = params
            .and_then(|params| serde_json::from_value::<BinaryIdentityRequestV1>(params).ok())
            .ok_or_else(|| {
                invalid_params("perl/binaryIdentity: params must be a binary identity request")
            })?;

        let response = self.binary_identity_state().respond(request);
        serde_json::to_value(response).map(Some).map_err(|error| {
            internal_error(&format!("perl/binaryIdentity: response serialization failed: {error}"))
        })
    }

    fn binary_identity_state(&self) -> BinaryIdentityTransportStateV1 {
        BinaryIdentityTransportStateV1 {
            server: BinaryIdentityPacketV1::embedded_server(env!("CARGO_PKG_VERSION")),
            dap: None,
            server_instance_id: self.server_instance_id.clone(),
            // The two generations move when workspace folders or configuration
            // change, and when project metadata is re-read.
            environment_snapshot_id: format!(
                "env:{}.{}",
                self.workspace_identity_generation.load(Ordering::SeqCst),
                self.dependency_facts_generation.load(Ordering::SeqCst),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_server_reports_its_own_instance_id() {
        let first = LspServer::new().binary_identity_state();
        let second = LspServer::new().binary_identity_state();
        assert_ne!(first.server_instance_id, second.server_instance_id);
    }

    #[test]
    fn workspace_and_dependency_changes_move_the_environment_snapshot() {
        let server = LspServer::new();
        let initial = server.binary_identity_state().environment_snapshot_id;
        assert_eq!(server.binary_identity_state().environment_snapshot_id, initial);

        server.invalidate_workspace_identity();
        let after_workspace = server.binary_identity_state().environment_snapshot_id;
        assert_ne!(after_workspace, initial);

        server.dependency_facts_generation.fetch_add(1, Ordering::SeqCst);
        assert_ne!(server.binary_identity_state().environment_snapshot_id, after_workspace);
    }
}
