//! Bounded personal dispatch: what a person confirms once, what the control
//! plane remembers of it, and what a secretary asks for under it.
//!
//! The kernel's [`SecretaryGrant`] is the only authority. A receipt here is
//! history: it never shows that a grant is still in force.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::secretary_work::{SecretaryGrant, SecretaryReminder};
use crate::{CommitteeId, EventId, SenatorName, Seq};

/// Most lines one confirmation can cover.
pub const MAX_LINES: usize = 20;

/// Everything one confirmation covers, exactly as the person saw it. The
/// batch and grant ids are fixed before the person is asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantBatch {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    pub id: EventId,
    pub confirmed_at: DateTime<Utc>,
    pub lines: Vec<SecretaryGrant>,
    /// Where each committee's log stood when its chair was read for the
    /// confirmation. A chair change after it, even one undone since, is one
    /// the person did not see.
    pub seen: BTreeMap<CommitteeId, Seq>,
}

/// One operation that took a slot: who asked, for which work item, and the
/// request it became. `root` is absent until the request is known to stand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchRecord {
    pub actor: SenatorName,
    /// Match a lost operation without exposing the request body.
    #[serde(default)]
    pub digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_of: Option<EventId>,
    pub item: EventId,
    pub operation: EventId,
    pub grant: EventId,
    pub slot: u32,
    pub committee: CommitteeId,
    pub root: Option<Seq>,
}

/// Limits the host applies on top of the kernel's, which has no longest
/// term and no largest count. Off unless the host turns it on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PersonalPolicy {
    pub enabled: bool,
    pub max_days: u16,
    pub max_requests: u32,
    pub max_children: u8,
}

impl PersonalPolicy {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl Default for PersonalPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            max_days: 30,
            max_requests: 50,
            max_children: 8,
        }
    }
}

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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    pub batch: EventId,
    pub grant: SecretaryGrant,
    pub line: LineState,
    pub standing: Standing,
    /// Slots bound to an operation, submitted or not. Never given back.
    pub bound: u32,
    /// Bound slots whose request is known to be in the log.
    pub submitted: u32,
    /// Known request ids for invalidating outstanding delivery permits.
    /// Older receipts lack this history. Never use it as authorization.
    #[serde(default)]
    pub root_events: Vec<EventId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchReceipt {
    pub id: EventId,
    pub confirmed_at: DateTime<Utc>,
    pub lines: Vec<GrantReceipt>,
}

/// One piece of work a secretary sends under a grant. `operation` names the
/// intent and stays the same over every retry, whatever the outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchIntent {
    pub operation: EventId,
    /// The team work item this belongs to.
    pub item: EventId,
    pub grant: EventId,
    pub body: String,
    /// The latest settled operation with the same item, committee and text,
    /// when sending that work again is intended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_of: Option<EventId>,
}

impl DispatchIntent {
    pub fn digest(&self) -> String {
        hex::encode(Sha256::digest(self.body.as_bytes()))
    }
}

/// The request an operation became. A receipt, not a permit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchReceipt {
    pub operation: EventId,
    pub grant: EventId,
    pub slot: u32,
    pub committee: CommitteeId,
    pub root: Seq,
    pub event: EventId,
    /// Found from an earlier attempt instead of submitted now.
    pub replayed: bool,
    /// The request stands in the log, but its grant is over: work that has
    /// not started will not start.
    #[serde(default)]
    pub ended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "code", content = "message", rename_all = "snake_case")]
pub enum PersonalError {
    #[error("personal dispatch is turned off on this Senate")]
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
    pub handover: Option<crate::handover::Handover>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyChange {
    Handover,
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

/// The local host's final checks for a new send. Runs under the desk's
/// turn lock and must never call back into the desk.
#[async_trait]
pub trait DispatchCheck: Send + Sync {
    async fn before_send(&self, grant: &SecretaryGrant) -> Result<(), PersonalError>;

    /// Recheck the hosted caller for evidence only. No dispatch follows.
    async fn before_expired_report(&self, grant: &SecretaryGrant) -> Result<(), PersonalError> {
        self.before_send(grant).await
    }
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

    /// A dismissed secretary can no longer read the team item. Let the
    /// desk check whether the original source needs an ended notice.
    async fn unavailable(&self, _actor: &SenatorName, _intent: &DispatchIntent) {}
    async fn review(
        &self,
        _actor: &SenatorName,
        _review: crate::handover::Review,
        _check: std::sync::Arc<dyn DispatchCheck>,
    ) -> Result<crate::handover::ReviewReceipt, PersonalError> {
        Err(PersonalError::Refused("handover not supported".into()))
    }
    async fn handover(
        &self,
        _source: crate::handover::HandoverSource,
        _goal: crate::handover::Goal,
    ) -> Result<crate::handover::HandoverReceipt, PersonalError> {
        Err(PersonalError::Refused("handover not supported".into()))
    }
    async fn handover_result(
        &self,
        _source: crate::handover::HandoverSource,
        _key: String,
    ) -> Result<crate::handover::HandoverResult, PersonalError> {
        Err(PersonalError::Disabled)
    }
    async fn intake(&self) -> Result<Vec<crate::handover::Intake>, PersonalError> {
        Ok(vec![])
    }
    /// Where the committee's log stands, for [`GrantBatch::seen`]. Read it
    /// before the chair.
    async fn position(&self, committee: &CommitteeId) -> Result<Seq, PersonalError>;
    /// Static reader paths the machine cannot infer from its own configuration.
    /// A host must positively attest to having checked its server configuration.
    fn reader_blocker(&self) -> Option<&'static str> {
        Some("unknown server readers")
    }

    /// Issue the lines the person just confirmed, in order, stopping at the
    /// first that fails. Repeating a batch resumes it with the same ids.
    async fn issue(&self, batch: GrantBatch) -> Result<BatchReceipt, PersonalError>;
    async fn receipts(&self) -> Result<Vec<GrantReceipt>, PersonalError>;
    /// The confirmation as it was recorded, to resume it unchanged.
    async fn confirmed(&self, batch: &EventId) -> Result<Option<GrantBatch>, PersonalError>;
    async fn revoke(&self, grant: &EventId) -> Result<GrantReceipt, PersonalError>;
    /// Every operation that took a slot, whether or not its grant still
    /// holds. An operation left without a request may have one in the log.
    async fn dispatched(&self) -> Result<Vec<DispatchRecord>, PersonalError>;
    /// The next private reminder for each currently appointed session.
    async fn replies(&self, agents: &[SenatorName]) -> Result<Vec<PersonalReply>, PersonalError>;
    /// Recheck appointment and access immediately before the transport handoff.
    async fn claim_reply(
        &self,
        reply: &PersonalReply,
        caller: Option<&CommitteeId>,
    ) -> Result<Option<Box<dyn ReplyDelivery>>, PersonalError>;
    /// `actor` is the session the host verified, never a name from a message.
    async fn dispatch(
        &self,
        actor: &SenatorName,
        intent: DispatchIntent,
        check: std::sync::Arc<dyn DispatchCheck>,
    ) -> Result<DispatchReceipt, PersonalError>;
}
