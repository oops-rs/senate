//! The kernel's [`SecretaryGrant`] is the only authority. A receipt here is
//! history: it never shows that a grant is still in force.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::secretary_work::{SecretaryGrant, SecretaryReminder};
use crate::{CommitteeId, EventId, SenatorName, Seq};

/// How far one line got. Lines take effect one by one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LineState {
    /// An earlier line failed, so this one was not attempted.
    NotTried,
    /// An attempt started and its result is not known.
    Unknown,
    Issued,
    /// The kernel refused it.
    Refused {
        reason: String,
    },
    /// A revocation started. Nothing is dispatched under the grant.
    Revoking,
    Revoked {
        at: DateTime<Utc>,
    },
}

/// Why a grant can no longer be used, as far as the host can tell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "standing", rename_all = "snake_case")]
pub enum Standing {
    /// Never issued, or not known to be.
    NotIssued,
    Revoked,
    Expired,
    /// The committee's chair changed after the grant was confirmed.
    ChairChanged,
    /// Nothing recorded here ended it. The kernel may still have retired
    /// it: it alone decides, at each dispatch.
    Unverified,
}

/// One line's receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantReceipt {
    pub grant: SecretaryGrant,
    pub line: LineState,
    pub standing: Standing,
    /// Known request ids for invalidating outstanding delivery permits.
    /// Older receipts lack this history. Never use it as authorization.
    #[serde(default)]
    pub root_events: Vec<EventId>,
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
    /// Local control plane only, after Speaker confirmation and reader admission.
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

    async fn receipts(&self) -> Result<Vec<GrantReceipt>, PersonalError>;
    async fn revoke(&self, grant: &EventId) -> Result<GrantReceipt, PersonalError>;
    /// The next private reminder for each currently appointed session.
    async fn replies(&self, agents: &[SenatorName]) -> Result<Vec<PersonalReply>, PersonalError>;
    /// Recheck appointment and access immediately before the transport handoff.
    async fn claim_reply(
        &self,
        reply: &PersonalReply,
        caller: Option<&CommitteeId>,
    ) -> Result<Option<Box<dyn ReplyDelivery>>, PersonalError>;
}
