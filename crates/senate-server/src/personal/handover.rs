//! Only the authenticated machine path can originate a handover.
use super::*;
use senate_core::handover::*;
fn denied() -> PersonalError {
    PersonalError::Refused("Invalid or unauthorized handover / 交办无效或未获授权".into())
}
use senate_core::derived_ids::{derived_event_id, valid_operation_key};
#[derive(Serialize, Deserialize)]
struct Record {
    operation: EventId,
    batch: EventId,
    handover: Handover,
    accepting: bool,
    statuses: Vec<HandoverStatus>,
}
fn record_key(id: &EventId) -> String {
    format!("{PREFIX}handover:{id}")
}
impl Record {
    fn receipt(&self) -> HandoverReceipt {
        HandoverReceipt {
            operation: self.operation.clone(),
            digest: self.handover.digest.clone(),
            state: Creation::Created,
        }
    }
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
        let scope = encode(&(
            self.store.epoch().await.map_err(stored)?,
            self.person()?.into_name(),
            source,
            key,
        ))?;
        Ok(derived_event_id(&["handover", &scope.to_string()]))
    }
    async fn record(&self, id: &EventId) -> Result<Option<Record>, PersonalError> {
        self.store
            .registry_value(&record_key(id))
            .await
            .map_err(stored)?
            .map(decode)
            .transpose()
    }
    pub(super) async fn result_for(
        &self,
        source: HandoverSource,
        key: String,
    ) -> Result<HandoverResult, PersonalError> {
        let id = self.operation(&source, &key).await?;
        let r = self.record(&id).await?.ok_or_else(denied)?;
        // Only the desk projection. Ordinary notes, even ones imitating a
        // report, never enter this list. No team read or live grant needed.
        Ok(HandoverResult {
            receipt: r.receipt(),
            statuses: r.statuses,
        })
    }
}
