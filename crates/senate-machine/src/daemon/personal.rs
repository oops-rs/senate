//! The local person's desk. Never served by generic dispatch or node links.
use super::*;
use crate::ipc::PersonalRequest;
use senate_core::personal::GrantReceipt;

impl Front {
    pub(super) async fn personal(
        &self,
        action: PersonalRequest,
    ) -> Result<Vec<GrantReceipt>, IpcError> {
        let shared = self.primary();
        let desk = shared
            .personal
            .as_ref()
            .filter(|_| self.hub.is_none())
            .ok_or_else(|| {
                IpcError::bad_request(shared.locale.pick(
                    "此机器没有个人授权台。请在控制面本机操作。",
                    "No personal desk on this machine. Use the control plane's own terminal.",
                ))
            })?;
        match action {
            PersonalRequest::View => desk.receipts().await,
            PersonalRequest::Revoke { grant } => desk.revoke(&grant).await.map(|line| vec![line]),
        }
        .map_err(|e| IpcError::bad_request(e.to_string()))
    }
}
