//! Explicit one-level work plans. Only the authenticated server issues a
//! delegated execution envelope. A displayed parent link is never a grant.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    Address, Event, EventId, ExecutionAuthMode, ExecutionAuthPayload, Name, SenatorName, Seq, meta,
};

/// Display-only link, also present on a child that still needs approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delegation {
    pub parent: Seq,
    pub parent_id: EventId,
    pub scope: String,
    pub expires_at: DateTime<Utc>,
}

/// The person approves exact work once per slot. An as-yet unnamed worker
/// requires an explicit choice of any local seat belonging to that person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Worker {
    Seat(SenatorName),
    AnyOwned,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Work {
    pub scope: String,
    pub body: String,
    pub worker: Worker,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationPlan {
    pub children: Vec<Work>,
    pub expires_at: DateTime<Utc>,
}

/// The current result of a server-side delivery check. Never persisted by
/// receivers. The parent decision itself also needs checking before handoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationPermit {
    pub event_id: EventId,
    pub grant_id: EventId,
    pub owner: Name,
    pub seat: SenatorName,
    pub expires_at: DateTime<Utc>,
}

pub fn grant_id(event: &Event) -> Option<EventId> {
    match ExecutionAuthPayload::of(event)?.mode {
        ExecutionAuthMode::Delegated { grant_id, .. } => Some(grant_id),
        ExecutionAuthMode::Direct
            if event.meta.contains_key(meta::DELEGATION_PLAN)
                && ExecutionAuthPayload::grant_of(event).is_some() =>
        {
            Some(event.id.clone())
        }
        _ => None,
    }
}

impl DelegationPermit {
    pub fn allows(
        &self,
        event: &Event,
        seat: &SenatorName,
        owner: &Name,
        now: DateTime<Utc>,
    ) -> bool {
        self.event_id == event.id
            && grant_id(event).as_ref() == Some(&self.grant_id)
            && &self.owner == owner
            && &self.seat == seat
            && event.to == [Address::senator(seat)]
            && now < self.expires_at
    }
}
