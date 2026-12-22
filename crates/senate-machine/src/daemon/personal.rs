//! The local person's desk. Never served by generic dispatch or node links.
use super::*;
use crate::ipc::PersonalRequest;
use senate_core::personal::GrantReceipt;

fn invalid(message: impl Into<String>) -> IpcError {
    IpcError::bad_request(message.into())
}

impl Front {
    fn personal_desk(&self) -> Result<&dyn PersonalDesk, IpcError> {
        let shared = self.primary();
        shared
            .personal
            .as_deref()
            .filter(|_| self.hub.is_none())
            .ok_or_else(|| {
                invalid(shared.locale.pick(
                    "此机器没有个人授权台。请在控制面本机操作。",
                    "No personal desk on this machine. Use the control plane's own terminal.",
                ))
            })
    }

    pub(super) async fn personal(
        &self,
        action: PersonalRequest,
    ) -> Result<Vec<GrantReceipt>, IpcError> {
        let desk = self.personal_desk()?;
        match action {
            PersonalRequest::View => desk.receipts().await,
            PersonalRequest::Revoke { grant } => desk.revoke(&grant).await.map(|receipt| {
                // Publish even on replay. A previous caller may have lost its reply.
                self.primary()
                    .revoke_personal_roots(&receipt.grant.committee, &receipt.root_events);
                vec![receipt]
            }),
            PersonalRequest::Chairs | PersonalRequest::EnableChairs { .. } => {
                return Err(invalid("Chair confirmation required"));
            }
        }
        .map_err(|e| invalid(e.to_string()))
    }
}
