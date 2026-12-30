//! Only the authenticated machine path can originate a handover.
use super::*;
use senate_core::handover::*;
fn denied() -> PersonalError {
    PersonalError::Refused("Invalid or unauthorized handover / 交办无效或未获授权".into())
}
use senate_core::derived_ids::{derived_event_id, valid_operation_key};
#[derive(Deserialize)]
struct Record {
    operation: EventId,
    handover: Handover,
    statuses: Vec<HandoverStatus>,
}
impl Personal {
    async fn operation(
        &self,
        source: &HandoverSource,
        key: &str,
    ) -> Result<EventId, PersonalError> {
        if !valid_operation_key(key) || !valid_operation_key(&source.name) {
            return Err(denied());
        }
        let scope = serde_json::to_value((
            self.store.epoch().await.map_err(stored)?,
            self.person()?.into_name(),
            source,
            key,
        ))
        .map_err(|e| PersonalError::Invalid(e.to_string()))?;
        Ok(derived_event_id(&["handover", &scope.to_string()]))
    }
    pub(super) async fn result_for(
        &self,
        source: HandoverSource,
        key: String,
    ) -> Result<HandoverResult, PersonalError> {
        let id = self.operation(&source, &key).await?;
        let r: Record = self
            .record(&format!("handover:{id}"))
            .await?
            .ok_or_else(denied)?;
        // Only the desk projection. Ordinary notes, even ones imitating a
        // report, never enter this list. No team read or live grant needed.
        Ok(HandoverResult {
            receipt: HandoverReceipt {
                operation: r.operation,
                digest: r.handover.digest,
                state: Creation::Created,
            },
            statuses: r.statuses,
        })
    }
}
