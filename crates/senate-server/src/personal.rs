//! The local desk: what only the person at the control plane can change, and
//! the private news of work that a secretary sent under a personal grant.
//!
//! Nobody can give such a grant any more, and none counts. The registry still
//! links the old operations to their requests, so that an answer reaches the
//! secretary who asked.

mod handover;
mod replies;
use senate_core::personal::{PersonalDesk, PersonalError, PersonalReply, ReplyDelivery};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, de::DeserializeOwned};
use sins::engine::host::{LocalIdentity, ops, procedure};
use sins::storage::{LogError, LogStore};
use sins::{Address, CommitteeId, Event, EventId, SenatorName, Seq};
use tokio::sync::Mutex;

/// The host's own registry namespace. No kernel key starts with it.
const PREFIX: &str = "senate-personal:v1:";

fn stored(error: LogError) -> PersonalError {
    PersonalError::Unknown(format!("the control plane's store did not answer: {error}"))
}

fn decode<T: DeserializeOwned>(value: serde_json::Value) -> Result<T, PersonalError> {
    serde_json::from_value(value)
        .map_err(|e| PersonalError::Unknown(format!("a personal receipt cannot be read: {e}")))
}

#[derive(Clone)]
pub struct Personal {
    pub(crate) governance: Option<Arc<crate::Admin>>,
    replies: Arc<replies::Replies>,
    ops: ops::Context,
    identity: LocalIdentity,
    store: Arc<dyn LogStore>,
    reader_blocker: Option<&'static str>,
}

impl Personal {
    #[cfg(feature = "test-support")]
    pub async fn fixture_secretary_scope(
        &self,
        change: sins::api::SetSecretaryScope,
    ) -> Result<sins::api::SecretaryScope, PersonalError> {
        ops::roles::set_secretary_scope(&self.ops, &self.person()?, change)
            .await
            .map_err(|e| PersonalError::Refused(e.to_string()))
    }

    pub(crate) fn new(
        ops: ops::Context,
        identity: LocalIdentity,
        store: Arc<dyn LogStore>,
        reader_blocker: Option<&'static str>,
        observer: Arc<sins::engine::host::Observation>,
    ) -> Self {
        Self {
            governance: None,
            replies: Arc::new(replies::Replies::new(observer)),
            ops,
            identity,
            store,
            reader_blocker,
        }
    }

    fn person(&self) -> Result<ops::Person, PersonalError> {
        self.identity
            .identify(&self.ops)
            .map_err(|e| PersonalError::Refused(e.message().to_owned()))
    }

    /// What the registry holds under `key` of this desk.
    async fn record<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, PersonalError> {
        self.store
            .registry_value(&format!("{PREFIX}{key}"))
            .await
            .map_err(stored)?
            .map(decode)
            .transpose()
    }
}

#[async_trait]
impl PersonalDesk for Personal {
    async fn enable_appointed_authority(&self) -> Result<(), PersonalError> {
        let person = self.person()?;
        let me = ops::me(&self.ops, &person, None)
            .await
            .map_err(|e| PersonalError::Refused(e.message().to_owned()))?;
        if !me.office.is_some_and(|o| {
            o.speaker.name().name() == &me.person && o.kind == sins::SenatorKind::Person
        }) || self.reader_blocker.is_some()
        {
            return Err(PersonalError::Refused(
                "Only the local Speaker can enable appointments / 仅本机议长可启用任命".into(),
            ));
        }
        self.governance
            .as_ref()
            .ok_or(PersonalError::Disabled)?
            .set_appointed_authority(true)
            .await
            .map_err(|e| PersonalError::Refused(e.to_string()))
    }

    async fn appoint_chair(
        &self,
        change: sins::api::AppointChair,
    ) -> Result<sins::api::AppointedChair, PersonalError> {
        ops::roles::appoint_chair(&self.ops, &self.person()?, change)
            .await
            .map_err(|e| PersonalError::Appointment {
                code: e.code().to_owned(),
                message: e.message().to_owned(),
            })
    }

    async fn list_secretary_scopes(
        &self,
        actor: Option<&SenatorName>,
    ) -> Result<Vec<sins::api::SecretaryScope>, PersonalError> {
        ops::roles::list_secretary_scopes(&self.ops, &self.person()?, actor)
            .await
            .map_err(|e| PersonalError::Appointment {
                code: e.code().to_owned(),
                message: e.message().to_owned(),
            })
    }

    async fn set_secretary_scope(
        &self,
        change: sins::api::SetSecretaryScope,
    ) -> Result<sins::api::SecretaryScope, PersonalError> {
        ops::roles::set_secretary_scope(&self.ops, &self.person()?, change)
            .await
            .map_err(|e| PersonalError::Appointment {
                code: e.code().to_owned(),
                message: e.message().to_owned(),
            })
    }

    async fn handover_result(
        &self,
        source: senate_core::handover::HandoverSource,
        key: String,
    ) -> Result<senate_core::handover::HandoverResult, PersonalError> {
        self.result_for(source, key).await
    }
    fn reader_blocker(&self) -> Option<&'static str> {
        self.reader_blocker
    }

    async fn replies(&self, agents: &[SenatorName]) -> Result<Vec<PersonalReply>, PersonalError> {
        self.replies.pending(self, agents).await
    }

    async fn claim_reply(
        &self,
        reply: &PersonalReply,
        caller: Option<&CommitteeId>,
    ) -> Result<Option<Box<dyn ReplyDelivery>>, PersonalError> {
        self.replies.claim(self, reply, caller).await
    }
}
