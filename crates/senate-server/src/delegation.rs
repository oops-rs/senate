//! A direct grant with a bounded list of one-use child requests. The parent
//! thread is the source of truth, including after a restart. No inference
//! from the displayed link, prompt, current role alone, or ordinary grants.
use chrono::{DateTime, Duration, Utc};
use senate_core::{
    Address, Delegation, DelegationPermit, DelegationPlan, Event, EventId, ExecutionAuthMode,
    ExecutionAuthPayload, Kind, Name, NewEvent, Roster, SenatorName, Seq, StatusPayload,
    StatusState, delegation::Worker, meta,
};
use serde_json::json;

use crate::auth::Grant;

pub(crate) const LAPSED: &str = "delegation missing, expired, revoked or out of scope";

pub(crate) fn valid_plan(plan: &DelegationPlan, now: DateTime<Utc>) -> bool {
    (1..=8).contains(&plan.children.len())
        && now < plan.expires_at
        && plan.expires_at <= now + Duration::hours(24)
        && plan.children.iter().all(|work| {
            !work.scope.trim().is_empty()
                && work.scope.len() <= 120
                && !work.scope.chars().any(char::is_control)
                && !work.body.trim().is_empty()
                && work.body.len() <= 16_384
        })
}

pub(crate) fn eligible(root: &Event, roster: &Roster) -> bool {
    root.thread.is_none()
        && root.kind == Kind::Request
        && root.to.len() == 1
        && !root.is_simulated()
        && !root.is_hosted_approval(&roster.people())
        && ![
            meta::EXECUTION_AUTH,
            meta::BATCH_DISPATCH,
            meta::ACTION_DISPATCH,
            meta::ORDER_RUN,
        ]
        .iter()
        .any(|key| root.meta.contains_key(*key))
}

pub(crate) struct Mandate<'a> {
    pub root: &'a Event,
    pub grant: &'a Event,
    pub owner: Name,
    pub chair: &'a SenatorName,
    pub plan: DelegationPlan,
}

impl<'a> Mandate<'a> {
    /// Locate only a direct, server-issued decision for this exact root.
    /// Revocation may still name a lapsed decision.
    pub fn read(history: &'a [Event]) -> Option<Self> {
        let root = history.first()?;
        let chair = root.to.first()?.as_senator()?;
        let id = ExecutionAuthPayload::grant_id(root);
        let grant = history.iter().find(|e| e.id == id)?;
        let auth = ExecutionAuthPayload::grant_of(grant)?;
        if auth.mode != ExecutionAuthMode::Direct
            || grant.from != Address::senior(&auth.authorized_by)
            || auth.target_event_id.as_ref() != Some(&root.id)
            || grant.thread != Some(root.seq)
            || grant.to != root.to
            || grant.committee != root.committee
        {
            return None;
        }
        let plan = serde_json::from_value(grant.meta.get(meta::DELEGATION_PLAN)?.clone()).ok()?;
        Some(Self {
            root,
            grant,
            owner: auth.authorized_by,
            chair,
            plan,
        })
    }

    pub fn active(&self, history: &[Event], roster: &Roster) -> bool {
        eligible(self.root, roster)
            && valid_plan(&self.plan, self.grant.ts)
            && !history.iter().any(|e| {
                e.meta.get(meta::DELEGATION_REVOKED) == Some(&json!(self.grant.id))
                    || e.meta.contains_key(meta::EXECUTION_REFUSED)
                    || StatusPayload::of(e).is_some_and(|s| {
                        s.state == StatusState::Archived
                            || s.takeover.is_some()
                            || (e.seq > self.grant.seq && s.state == StatusState::Suspended)
                    })
            })
    }

    pub fn authority(&self, worker: Option<SenatorName>) -> Grant {
        Grant::Delegation {
            owner: self.owner.clone(),
            chair: self.chair.clone(),
            worker,
            expires_at: self.plan.expires_at,
        }
    }

    fn child_id(&self, slot: u8) -> EventId {
        EventId::derived(
            self.grant.id.timestamp_ms(),
            &format!("delegation:{}:{slot}", self.grant.id),
        )
    }

    fn covers(&self, slot: u8, worker: &SenatorName, body: &str) -> bool {
        self.plan
            .children
            .get(usize::from(slot))
            .is_some_and(|work| {
                work.body == body
                    && match &work.worker {
                        Worker::Seat(seat) => seat == worker,
                        Worker::AnyOwned => true,
                    }
            })
    }

    /// A scope mismatch is a normal, unprivileged request. Never copy
    /// arbitrary metadata from the command to the new root.
    pub fn request(&self, id: EventId, slot: u8, worker: SenatorName, body: String) -> NewEvent {
        let covered = self.covers(slot, &worker, &body);
        let link = Delegation {
            parent: self.root.seq,
            parent_id: self.root.id.clone(),
            scope: self
                .plan
                .children
                .get(usize::from(slot))
                .filter(|_| covered)
                .map_or_else(
                    || "Outside approved scope".into(),
                    |work| work.scope.clone(),
                ),
            expires_at: self.plan.expires_at,
        };
        let event = NewEvent::new(
            self.root.committee.clone(),
            Kind::Request,
            Address::senator(self.chair),
            body,
        )
        .to(Address::senator(&worker))
        .with_meta(meta::DELEGATION, json!(link));
        if !covered {
            return event
                .with_id(id)
                .with_meta(meta::DELEGATION_PENDING, json!(self.root.seq));
        }
        let auth = ExecutionAuthPayload {
            authorized_by: self.owner.clone(),
            note: None,
            target_event_id: None,
            mode: ExecutionAuthMode::Delegated {
                parent: self.root.seq,
                grant_id: self.grant.id.clone(),
                slot,
                worker,
            },
        };
        event
            .with_id(self.child_id(slot))
            .with_meta(meta::EXECUTION_AUTH, auth.value())
    }

    /// Recheck the stored (or about-to-be-written) binding. The seat and
    /// chair come from the serialized writer, not the sending session.
    pub fn permit(
        &self,
        event: &Event,
        history: &[Event],
        roster: &Roster,
        chair: Option<&SenatorName>,
        joined: impl Fn(&SenatorName) -> bool,
    ) -> Option<DelegationPermit> {
        if chair != Some(self.chair) || !joined(self.chair) || !self.active(history, roster) {
            return None;
        }
        let worker = if event.id == self.grant.id {
            if event != self.grant {
                return None;
            }
            None
        } else {
            let auth = ExecutionAuthPayload::of(event)?;
            let ExecutionAuthMode::Delegated {
                parent,
                grant_id,
                slot,
                worker,
            } = auth.mode
            else {
                return None;
            };
            if event.committee != self.root.committee
                || event.thread.is_some()
                || event.kind != Kind::Request
                || event.from != Address::senator(self.chair)
                || event.to != [Address::senator(&worker)]
                || parent != self.root.seq
                || grant_id != self.grant.id
                || auth.authorized_by != self.owner
                || auth.target_event_id.is_some()
                || event.id != self.child_id(slot)
                || !joined(&worker)
                || !self.covers(slot, &worker, &event.body)
            {
                return None;
            }
            Some(worker)
        };
        self.authority(worker.clone())
            .holds(roster, &self.owner)
            .then(|| DelegationPermit {
                event_id: event.id.clone(),
                grant_id: self.grant.id.clone(),
                owner: self.owner.clone(),
                seat: worker.unwrap_or_else(|| self.chair.clone()),
                expires_at: self.plan.expires_at,
            })
    }
}

pub(crate) fn parent(auth: &ExecutionAuthPayload, thread: Option<Seq>, plan: bool) -> Option<Seq> {
    match auth.mode {
        ExecutionAuthMode::Delegated { parent, .. } => Some(parent),
        ExecutionAuthMode::Direct if plan => thread,
        _ => None,
    }
}
