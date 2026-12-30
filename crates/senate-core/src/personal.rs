//! What only the local person's desk can do, and the private news of requests
//! that a secretary sent under a personal grant. No such grant counts any more.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::api::Me;
use crate::secretary_work::SecretaryReminder;
use crate::{CommitteeId, SenatorKind, SenatorName, Seq};

/// Whether the person `me` is about leads the Senate that answered: they are
/// its Speaker, or run the agent that is. How work is given out there is for
/// them to decide. Nobody leads through the built-in session or a service.
pub fn leads(me: &Me) -> bool {
    let Some(office) = &me.office else {
        return false;
    };
    match office.kind {
        SenatorKind::Person => office.speaker.name().name() == &me.person,
        SenatorKind::Agent => office
            .speaker_here()
            .is_some_and(|speaker| me.agents.contains(speaker)),
        SenatorKind::Team | SenatorKind::Service | SenatorKind::BuiltIn => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "code", content = "message", rename_all = "snake_case")]
pub enum PersonalError {
    #[error("the local desk does not support this operation")]
    Disabled,
    #[error("{message}")]
    Appointment { code: String, message: String },
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Refused(String),
    /// The same id was used before with different terms.
    #[error("{0}")]
    Conflict(String),
    /// The outcome is not known. Retry only with the same ids.
    #[error("{0}")]
    Unknown(String),
}

/// A pointer into the original log, never a copy of the reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersonalReply {
    pub reminder: SecretaryReminder,
    pub committee: CommitteeId,
    pub root: Seq,
    pub seq: Seq,
    pub change: ReplyChange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyChange {
    TakenUp,
    Blocked,
    Revised,
    AwaitingAcceptance,
    Answer,
}

/// Exclusive handoff. Dropping it before acceptance leaves the event pending.
#[async_trait]
pub trait ReplyDelivery: Send + Sync {
    fn readable(&self) -> bool;
    async fn acknowledge(self: Box<Self>) -> Result<(), PersonalError>;
}

/// The control plane's in-process personal desk. It is a handle, never a
/// route: a compute node's API calls run with this machine's own identity,
/// so a route here would answer to every node.
#[async_trait]
pub trait PersonalDesk: Send + Sync {
    /// Let appointed chairs give work. Local control plane only, after whoever
    /// [leads](leads) the Senate confirmed it and every reader was admitted.
    async fn enable_appointed_authority(&self) -> Result<(), PersonalError> {
        Err(PersonalError::Disabled)
    }
    /// The host must distinguish the person from sessions sharing their identity.
    async fn appoint_chair(
        &self,
        _change: crate::api::AppointChair,
    ) -> Result<crate::api::AppointedChair, PersonalError> {
        Err(PersonalError::Disabled)
    }

    /// Local Speaker only. This never goes through a node's shared token.
    async fn list_secretary_scopes(
        &self,
        _actor: Option<&SenatorName>,
    ) -> Result<Vec<crate::api::SecretaryScope>, PersonalError> {
        Err(PersonalError::Disabled)
    }

    async fn set_secretary_scope(
        &self,
        _change: crate::api::SetSecretaryScope,
    ) -> Result<crate::api::SecretaryScope, PersonalError> {
        Err(PersonalError::Disabled)
    }

    async fn handover_result(
        &self,
        _source: crate::handover::HandoverSource,
        _key: String,
    ) -> Result<crate::handover::HandoverResult, PersonalError> {
        Err(PersonalError::Disabled)
    }
    /// Static reader paths the machine cannot infer from its own configuration.
    /// A host must positively attest to having checked its server configuration.
    fn reader_blocker(&self) -> Option<&'static str> {
        Some("unknown server readers")
    }

    /// The next private reminder for each currently appointed session.
    async fn replies(&self, agents: &[SenatorName]) -> Result<Vec<PersonalReply>, PersonalError>;
    /// Recheck appointment and access immediately before the transport handoff.
    async fn claim_reply(
        &self,
        reply: &PersonalReply,
        caller: Option<&CommitteeId>,
    ) -> Result<Option<Box<dyn ReplyDelivery>>, PersonalError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_person_leads_as_speaker_or_through_an_agent_of_theirs() {
        let leads = |kind: &str, speaker: &str| {
            let me = json!({
                "person": "alice", "agents": ["lead"],
                "office": {"kind": kind, "speaker": speaker},
            });
            leads(&serde_json::from_value(me).unwrap())
        };
        assert!(leads("person", "senator::alice"));
        assert!(leads("agent", "senator::lead"));
        // A person keeps their handle in the Senate above, an agent does not.
        assert!(leads("person", "/acme::senator::alice"));
        assert!(!leads("agent", "/acme::senator::lead"));
        assert!(!leads("person", "senator::bob"));
        assert!(!leads("agent", "senator::foreign"));
        assert!(!leads("built_in", "senator::lead"));
        assert!(!leads("service", "senator::alice"));
        let nobody = json!({"person": "alice", "agents": ["lead"]});
        assert!(!super::leads(&serde_json::from_value(nobody).unwrap()));
    }
}
