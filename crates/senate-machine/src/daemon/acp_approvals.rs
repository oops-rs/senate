//! Permission requests a `senate acp` session waits on: listed with the
//! other approvals (`senate inbox`, the app), answered by
//! `senate session approve` or the app through the session's own socket,
//! and, for a hosted session nobody attends, announced like Codex's.

use super::*;
use crate::ipc::AcpPermissionChange;

impl Front {
    // Delivery can already hold a binding read lock while waiting for the
    // adapter. Check the current store snapshot without queuing behind a writer.
    pub(super) fn verify_acp_adapter(
        &self,
        peer: Option<u32>,
        id: &str,
        incarnation: u64,
        socket: &Path,
    ) -> Result<(), IpcError> {
        let shared = self.primary();
        let session = shared
            .store
            .session(id)
            .map_err(internal)?
            .filter(|s| {
                s.runtime == Runtime::Acp
                    && s.is_live()
                    && peer.is_some()
                    && s.claude_pid == peer
                    && !shared.hosts.unpublished(id)
                    && s.incarnation == incarnation
                    && s.socket.as_deref() == Some(socket)
            })
            .ok_or_else(|| IpcError::bad_request("invalid ACP adapter binding"))?;
        self.verify_session_instance(peer, &session)
    }

    pub(super) async fn on_acp_permission(
        self: &Arc<Self>,
        peer: Option<u32>,
        session_id: &str,
        permission: u64,
        incarnation: u64,
        socket: &Path,
        change: AcpPermissionChange,
    ) -> Result<serde_json::Value, IpcError> {
        let shared = self.primary();
        let _binding = shared.session_bindings.read().await;
        let check = {
            let front = Arc::downgrade(self);
            let id = session_id.to_owned();
            let socket = socket.to_owned();
            move || {
                let Some(front) = front.upgrade() else {
                    return false;
                };
                front
                    .verify_acp_adapter(peer, &id, incarnation, &socket)
                    .is_ok()
            }
        };
        if !check() {
            return Err(IpcError::bad_request("invalid ACP adapter binding"));
        }
        match change {
            AcpPermissionChange::Opened { kind, decisions } => {
                shared
                    .relay
                    .acp_opened(
                        session_id,
                        permission,
                        incarnation,
                        socket.to_owned(),
                        crate::approvals::AcpRequest {
                            kind,
                            decisions,
                            current: Box::new(check),
                        },
                    )
                    .map_err(IpcError::bad_request)?;
            }
            AcpPermissionChange::Closed => {
                shared
                    .relay
                    .acp_closed(session_id, permission, incarnation, socket)
            }
        }
        Ok(serde_json::json!({}))
    }
}
