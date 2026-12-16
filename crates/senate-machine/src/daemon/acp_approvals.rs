//! Permission requests a `senate acp` session waits on: listed with the
//! other approvals (`senate inbox`, the app), answered by
//! `senate session approve` or the app through the session's own socket,
//! and, for a hosted session nobody attends, announced like Codex's.

use super::*;
use crate::ipc::AcpPermissionChange;

impl Shared {
    /// The session's ownership was checked with its claim
    /// ([`approval_guard::session_id_claim`]).
    pub(super) fn on_acp_permission(
        &self,
        session_id: &str,
        permission: u64,
        change: AcpPermissionChange,
    ) -> Result<serde_json::Value, IpcError> {
        let session = self
            .store
            .session(session_id)
            .map_err(internal)?
            .filter(|session| session.runtime == Runtime::Acp && session.is_live())
            .ok_or_else(|| IpcError::bad_request("no live ACP session by that ID"))?;
        match change {
            AcpPermissionChange::Opened {
                summary,
                kind,
                input,
            } => {
                let socket = session
                    .socket
                    .clone()
                    .ok_or_else(|| IpcError::bad_request("the ACP session has no socket"))?;
                self.relay.acp_opened(
                    session_id,
                    permission,
                    session.incarnation,
                    socket,
                    crate::approvals::AcpRequest {
                        kind,
                        summary: &summary,
                        input,
                        cwd: Some(session.cwd.to_string_lossy().into_owned()),
                    },
                );
            }
            AcpPermissionChange::Closed => {
                self.relay
                    .acp_closed(session_id, permission, session.incarnation)
            }
        }
        Ok(serde_json::json!({}))
    }
}
