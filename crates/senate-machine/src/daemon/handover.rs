use super::*;
use senate_core::personal::PersonalError;

pub(super) fn handover_error(error: PersonalError) -> IpcError {
    match error {
        PersonalError::Unknown(reason) => IpcError::new(
            codes::HANDOVER_UNKNOWN,
            format!(
                "Outcome unknown. Look up the original operation / 结果未知，请核对原操作: {reason}"
            ),
        ),
        PersonalError::Conflict(reason) => IpcError::new(codes::HANDOVER_CONFLICT, reason),
        PersonalError::Refused(reason) => IpcError::new(codes::HANDOVER_REFUSED, reason),
        other => IpcError::bad_request(other.to_string()),
    }
}
impl Front {
    pub(super) async fn outside(&self, request: Request, local: bool, hosted: bool) -> Reply {
        if !local || hosted {
            return Reply::err(IpcError::bad_request(
                "Use the local account outside a hosted session / 请在托管会话外使用本机账户",
            ));
        }
        if matches!(request, Request::OutsideHandover { .. }) {
            return Self::intake_retired();
        }
        if let Some(hub) = self.hub_route() {
            return hub.call(&request, true).await;
        }
        self.outside_at(self.machines.local(), request).await
    }
    fn intake_retired() -> Reply {
        Reply::err(IpcError::new(
            codes::HANDOVER_REFUSED,
            "New handovers are unavailable / 暂不接受新交办",
        ))
    }
    pub(super) async fn outside_at(&self, machine: &str, request: Request) -> Reply {
        let shared = self.primary();
        let Some(desk) = shared.personal.as_ref().filter(|_| self.hub.is_none()) else {
            return Reply::err(IpcError::bad_request("Handover not supported / 不支持交办"));
        };
        let source = |name| senate_core::handover::HandoverSource {
            machine: machine.to_owned(),
            name,
        };
        match request {
            Request::OutsideHandover { .. } => Self::intake_retired(),
            Request::HandoverResult { name, key } => wrap(
                desk.handover_result(source(name), key)
                    .await
                    .map_err(handover_error),
            ),
            _ => Reply::err(IpcError::bad_request("Expected handover / 请使用交办操作")),
        }
    }
}
