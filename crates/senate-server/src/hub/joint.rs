use super::{ServerHub, log_error};
use senate_core::{HubError, joint::JointCommittee};

const PREFIX: &str = "joint:";

impl ServerHub {
    pub(crate) async fn joint_event(
        &self,
        committee: &senate_core::CommitteeId,
        id: &senate_core::EventId,
    ) -> Result<Option<senate_core::Event>, HubError> {
        self.store.get_by_id(committee, id).await.map_err(log_error)
    }

    pub(crate) async fn joints(&self) -> Result<Vec<JointCommittee>, HubError> {
        self.store
            .registry(PREFIX)
            .await
            .map_err(log_error)?
            .into_iter()
            .map(|(_, value)| {
                serde_json::from_value(value).map_err(|e| HubError::Other(Box::new(e)))
            })
            .collect()
    }

    pub(crate) async fn insert_joint(&self, joint: &JointCommittee) -> Result<bool, HubError> {
        let value = serde_json::to_value(joint).map_err(|e| HubError::Other(Box::new(e)))?;
        self.store
            .insert_registry(&format!("{PREFIX}{}", joint.mandate.name), value)
            .await
            .map_err(log_error)
    }

    pub(crate) async fn save_joint(&self, joint: &JointCommittee) -> Result<(), HubError> {
        let value = serde_json::to_value(joint).map_err(|e| HubError::Other(Box::new(e)))?;
        self.store
            .put_registry(&format!("{PREFIX}{}", joint.mandate.name), Some(value))
            .await
            .map_err(log_error)
    }
}
