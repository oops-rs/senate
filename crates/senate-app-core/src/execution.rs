//! Authorize or refuse a pending request in its own thread, from the app.
//!
//! - What the person sees: each request's state, its scope, who asks, who
//!   would act on it and, when it is a delegated child, its parent
//!   ([`ExecutionRequest`] on [`crate::reads::ThreadView`]).
//! - What they do: the server's own thread operation
//!   ([`ThreadOperation::Authorize`]), the one `senate thread authorize`
//!   sends, as the person and never as a session
//!   ([`AppCore::decide_execution`]). The daemon asks them to confirm in
//!   person (Touch ID on this Mac), and a paired Mac serves it only to a
//!   device that just verified its user (`user_verified`).
//! - The server decides: one grant or refusal per request, a retry with
//!   the same id returns the first. When it refuses because the request
//!   was decided or closed meanwhile, the app is told so
//!   ([`CoreError::Stale`]) with what the request now is.
//!
//! The view here only decides what to offer. It mirrors the server's
//! rules so that the app offers neither choice on a request the server
//! would refuse, and it fails closed: a root carrying any authorization,
//! even one this build cannot read, is not pending.

use std::time::SystemTime;

use senate_core::api::ThreadOperation;
use senate_core::{
    CommitteeId, Event, ExecutionAuthPayload, Kind, Locale, Seq, StatusPayload, StatusState,
    meta::{self, DELEGATION, DELEGATION_BUDGET, DELEGATION_REVOKED, DELEGATION_USAGE},
};
use senate_machine::ipc::{Posted, Request, SessionSelector, ThreadReply};
use serde::Deserialize;

use crate::ffi::{AppCore, CoreError};

/// Where a request stands on execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ExecutionState {
    /// Waits on a person: Authorize or Refuse.
    Pending,
    Authorized,
    Refused,
    /// It was authorized through its parent, whose delegated authority
    /// was withdrawn since.
    Revoked,
    /// The thread was closed before anyone decided.
    Closed,
}

/// A request to one senator, as the person decides on it.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ExecutionRequest {
    pub state: ExecutionState,
    /// What it asks to be done: its first line.
    pub scope: String,
    /// Who asks, as shown elsewhere in the thread.
    pub requester: String,
    /// Who would act on it.
    pub destination: String,
    /// The request it was delegated under, when it carries one.
    pub parent: Option<ExecutionParent>,
    /// Who decided and how, once decided.
    pub decided: Option<String>,
    /// Pending and addressed to its committee's current chair: an
    /// Authorize also lets the chair delegate subtasks to the person's
    /// agents on the committee, one level, within the server's policy
    /// (which the app cannot read before: the budget shows once granted).
    pub delegates: bool,
    /// What its authorization let its chair delegate, and what was.
    pub budget: Option<ExecutionBudget>,
}

/// The delegation a request's authorization gave its chair, as its thread
/// records it. A record of what was granted and used, not of what still
/// holds: expiry, revocation or a new chair end it without a word here.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ExecutionBudget {
    pub limit: u32,
    pub expires_at: SystemTime,
    pub used: u32,
    pub remaining: u32,
    pub revoked: bool,
    /// The children delegated under it, oldest first.
    pub children: Vec<DelegatedChild>,
}

/// One child request delegated under a parent's budget.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DelegatedChild {
    pub seq: u64,
    /// Who it went to, as a mention.
    pub worker: String,
    /// Its place in the budget (from 0); `None`: over the budget, so it
    /// waits on a person.
    pub slot: Option<u32>,
}

/// A delegated child's parent request, on the same committee.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ExecutionParent {
    pub seq: u64,
    /// The approved part of the parent's work this child is.
    pub scope: String,
    pub expires_at: SystemTime,
    /// Its place in the parent's budget (from 0); `None`: outside it, so
    /// it waits on a person.
    pub slot: Option<u32>,
}

/// The result of [`AppCore::decide_execution`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ExecutionOutcome {
    /// `Authorized` or `Refused`.
    pub state: ExecutionState,
    /// The decision's seq in the request's thread.
    pub seq: u64,
    /// It was already recorded (a retry, or the same decision made
    /// elsewhere); nothing new was written.
    pub duplicate: bool,
}

/// A delegated request's parent record, read leniently for display only:
/// an older record without every field still shows.
#[derive(Deserialize)]
struct Delegation {
    parent: u64,
    scope: String,
    expires_at: chrono::DateTime<chrono::Utc>,
    #[serde(default)]
    slot: Option<u32>,
}

#[derive(Deserialize)]
struct Budget {
    limit: u32,
    expires_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Deserialize)]
struct Usage {
    grant_id: String,
    child: u64,
    worker: String,
    #[serde(default)]
    slot: Option<u32>,
    used: u32,
    remaining: u32,
}

/// The request `events` (root first) opens, as the person decides on it;
/// `None` when no execution decision applies to it. `parent_events` is
/// the parent's thread, read only to see whether a delegated grant was
/// revoked.
pub(crate) fn request(
    events: &[Event],
    root: Seq,
    parent_events: Option<&[Event]>,
    locale: Locale,
) -> Option<ExecutionRequest> {
    let root = events
        .iter()
        .find(|e| e.seq == root && e.thread.is_none())?;
    let decidable = (root.kind == Kind::Request
        || (root.kind == Kind::Question && root.meta.contains_key(meta::THREAD_FORWARD)))
        && root.meta.get(meta::HOSTED_APPROVAL) != Some(&serde_json::Value::Bool(true))
        && matches!(root.to.as_slice(), [to] if to.as_senator().is_some());
    if !decidable {
        return None;
    }
    let parent = root
        .meta
        .get(DELEGATION)
        .and_then(|value| Delegation::deserialize(value).ok())
        .map(|d| ExecutionParent {
            seq: d.parent,
            scope: d.scope,
            expires_at: d.expires_at.into(),
            slot: d.slot,
        });
    let shown = |e: &Event| crate::reads::thread_event(e, None, locale);
    let decision = events.iter().find(|e| {
        e.thread == Some(root.seq)
            && (ExecutionAuthPayload::grant_of(e).is_some()
                || e.meta.contains_key(meta::EXECUTION_REFUSED))
    });
    let (state, decided) = if let Some(auth) = ExecutionAuthPayload::of(root) {
        let state = if revoked(root, parent_events) || personal_ended(root, events) {
            ExecutionState::Revoked
        } else {
            ExecutionState::Authorized
        };
        (state, Some(auth.badge(locale)))
    } else if let Some(e) = decision {
        let state = if e.meta.contains_key(meta::EXECUTION_REFUSED) {
            ExecutionState::Refused
        } else {
            ExecutionState::Authorized
        };
        (state, Some(shown(e).by))
    } else if closed(events, root.seq) {
        (ExecutionState::Closed, None)
    } else {
        (ExecutionState::Pending, None)
    };
    Some(ExecutionRequest {
        state,
        scope: root
            .body
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or_default()
            .to_string(),
        requester: shown(root).by,
        destination: root.to[0].in_text(),
        parent,
        decided,
        delegates: false,
        budget: budget(events),
    })
}

/// The budget an authorization note in `events` records, with the usage
/// and revocation notes that name it.
fn budget(events: &[Event]) -> Option<ExecutionBudget> {
    let (grant, budget) = events.iter().find_map(|e| {
        let budget = Budget::deserialize(e.meta.get(DELEGATION_BUDGET)?).ok()?;
        Some((e.id.to_string(), budget))
    })?;
    let names = |key: &str, e: &Event| {
        e.meta.get(key).and_then(serde_json::Value::as_str) == Some(grant.as_str())
    };
    let usage: Vec<Usage> = events
        .iter()
        .filter_map(|e| Usage::deserialize(e.meta.get(DELEGATION_USAGE)?).ok())
        .filter(|u| u.grant_id == grant)
        .collect();
    Some(ExecutionBudget {
        limit: budget.limit,
        expires_at: budget.expires_at.into(),
        used: usage.last().map_or(0, |u| u.used),
        remaining: usage.last().map_or(budget.limit, |u| u.remaining),
        revoked: events.iter().any(|e| names(DELEGATION_REVOKED, e)),
        children: usage
            .into_iter()
            .map(|u| DelegatedChild {
                seq: u.child,
                worker: u.worker.parse::<senate_core::SenatorName>().map_or_else(
                    |_| u.worker.clone(),
                    |w| senate_core::Address::senator(&w).in_text(),
                ),
                slot: u.slot,
            })
            .collect(),
    })
}

/// Say what an Authorize also gives when `request` waits and is addressed
/// to its committee's current `chair`.
pub(crate) fn note_chair(request: &mut ExecutionRequest, chair: Option<&senate_core::SenatorName>) {
    request.delegates = request.state == ExecutionState::Pending
        && chair.is_some_and(|c| senate_core::Address::senator(c).in_text() == request.destination);
}

/// The thread's last status (an assignment aside) archived it.
fn closed(events: &[Event], root: Seq) -> bool {
    events
        .iter()
        .filter(|e| e.thread == Some(root))
        .filter(|e| senate_core::task::mailbox_assignee(e).is_none())
        .filter_map(StatusPayload::of)
        .next_back()
        .is_some_and(|s| s.state == StatusState::Archived)
}

/// The parent grant a delegated root's authorization stands on.
fn delegated_grant(root: &Event) -> Option<&str> {
    root.meta.get(DELEGATION)?;
    root.meta
        .get(meta::EXECUTION_AUTH)?
        .get("mode")?
        .get("grant_id")?
        .as_str()
}

fn revoked(root: &Event, parent_events: Option<&[Event]>) -> bool {
    let (Some(grant), Some(parent)) = (delegated_grant(root), parent_events) else {
        return false;
    };
    parent.iter().any(|e| {
        e.meta
            .get(DELEGATION_REVOKED)
            .and_then(serde_json::Value::as_str)
            == Some(grant)
    })
}

/// Whether a personal secretary's root was ended. It is its own grant, so
/// the note naming it is in its own thread.
fn personal_ended(root: &Event, events: &[Event]) -> bool {
    ExecutionAuthPayload::of(root).is_some_and(|auth| {
        matches!(
            auth.mode,
            senate_core::ExecutionAuthMode::PersonalSecretary { .. }
        )
    }) && events.iter().any(|e| {
        e.thread == Some(root.seq)
            && e.meta
                .get(DELEGATION_REVOKED)
                .and_then(serde_json::Value::as_str)
                == Some(root.id.to_string().as_str())
    })
}

/// The parent thread to read for `reply`: its root's, when that root is
/// authorized through a delegated grant.
pub(crate) fn parent_to_check(reply: &ThreadReply) -> Option<Seq> {
    let root = reply.events.iter().find(|e| e.seq == reply.root)?;
    delegated_grant(root)?;
    let delegation = Delegation::deserialize(root.meta.get(DELEGATION)?).ok()?;
    Some(Seq(delegation.parent))
}

fn stale_text(locale: Locale, root: u64, now: Option<&ExecutionRequest>) -> String {
    let what = match now.map(|r| r.state) {
        Some(ExecutionState::Authorized) => locale.pick("已被授权", "was already authorized"),
        Some(ExecutionState::Refused) => locale.pick("已被拒绝", "was already refused"),
        Some(ExecutionState::Revoked) => {
            locale.pick("的委派授权已被撤回", "had its delegated authority revoked")
        }
        Some(ExecutionState::Closed) => locale.pick("已关闭", "was closed"),
        Some(ExecutionState::Pending) => return String::new(),
        None => locale.pick("已不再等待授权", "no longer waits on an authorization"),
    };
    match locale {
        Locale::Zh => format!("请求 #{root} {what}。"),
        Locale::En => format!("Request #{root} {what}."),
    }
}

#[uniffi::export]
impl AppCore {
    /// Authorize (`refuse` false) or refuse execution of the request
    /// rooted at `root`, in its own thread, as the person. Keep `id`
    /// ([`AppCore::new_desk_action_id`]) across retries of one decision:
    /// the server answers a retry with the first result. A request decided
    /// or closed meanwhile fails with [`CoreError::Stale`], saying what it
    /// now is. `user_verified` as for [`AppCore::approve`].
    #[uniffi::method(default(user_verified = false))]
    pub async fn decide_execution(
        &self,
        committee: String,
        root: u64,
        id: String,
        refuse: bool,
        user_verified: bool,
    ) -> Result<ExecutionOutcome, CoreError> {
        let committee = self.committee_id(&committee)?;
        let id = id.parse().map_err(|e| CoreError::Invalid {
            message: format!("id {id:?}: {e}"),
        })?;
        let request = Request::ThreadMutate {
            session: SessionSelector::default(),
            committee: committee.clone(),
            thread: Seq(root),
            id,
            operation: ThreadOperation::Authorize { refuse },
        };
        let changed = committee.clone();
        let decided: Result<Posted, CoreError> = self
            .on_runtime_as(user_verified, move |driver| async move {
                let posted = driver.read(&request).await;
                tokio::spawn(async move { driver.refresh_committee(&changed).await });
                posted
            })
            .await;
        match decided {
            Ok(posted) => Ok(ExecutionOutcome {
                state: if refuse {
                    ExecutionState::Refused
                } else {
                    ExecutionState::Authorized
                },
                seq: posted.seq.0,
                duplicate: posted.duplicate,
            }),
            Err(error) => {
                // Refused: say so plainly when the request is no longer
                // pending. Unreadable (offline), the daemon's words stand.
                let Ok(now) = self.read_execution(&committee, root).await else {
                    return Err(error);
                };
                match now {
                    Some(ExecutionRequest {
                        state: ExecutionState::Pending,
                        ..
                    }) => Err(error),
                    now => Err(CoreError::Stale {
                        message: stale_text(self.locale(), root, now.as_ref()),
                    }),
                }
            }
        }
    }
}

impl AppCore {
    /// The thread's events, and its parent's when a delegated grant needs
    /// checking, without moving the read marker.
    pub(crate) async fn read_thread(
        &self,
        committee: &CommitteeId,
        root: u64,
        mark_seen: bool,
    ) -> Result<(ThreadReply, Option<Vec<Event>>), CoreError> {
        let request = Request::Thread {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
            thread: Seq(root),
            mark_seen,
        };
        let committee = committee.clone();
        self.on_runtime(move |driver| async move {
            let reply = driver.read::<ThreadReply>(&request).await?;
            if mark_seen {
                // Its read state changed: the inboxes follow, in the
                // background, so the thread shows without waiting.
                let again = std::sync::Arc::clone(&driver);
                let committee = committee.clone();
                tokio::spawn(async move { again.refresh_committee(&committee).await });
            }
            let parent = match parent_to_check(&reply) {
                // Display only: unreadable, the child shows as authorized.
                Some(parent) => driver
                    .read::<ThreadReply>(&Request::Thread {
                        session: SessionSelector::default(),
                        committee: Some(committee),
                        thread: parent,
                        mark_seen: false,
                    })
                    .await
                    .ok()
                    .map(|p| p.events),
                None => None,
            };
            Ok((reply, parent))
        })
        .await
    }

    async fn read_execution(
        &self,
        committee: &CommitteeId,
        root: u64,
    ) -> Result<Option<ExecutionRequest>, CoreError> {
        let (reply, parent) = self.read_thread(committee, root, false).await?;
        Ok(request(
            &reply.events,
            reply.root,
            parent.as_deref(),
            self.locale(),
        ))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use chrono::Utc;
    use senate_core::{Address, EventId, ExecutionAuthMode, Name, SenatorName};

    fn senator(name: &str) -> Address {
        Address::senator(&name.parse::<SenatorName>().unwrap())
    }

    fn event(seq: u64, kind: Kind, to: &[&str]) -> Event {
        Event {
            seq: Seq(seq),
            committee: CommitteeId::new("refund-v2").unwrap(),
            id: EventId::new(),
            ts: Utc::now(),
            kind,
            from: senator("lead"),
            to: to.iter().map(|t| senator(t)).collect(),
            thread: (seq != 1).then_some(Seq(1)),
            on_behalf_of: None,
            source: None,
            body: "Write the exporter\nin full".into(),
            refs: None,
            mirror: None,
            meta: Default::default(),
        }
    }

    fn grant(root: &Event, seq: u64) -> Event {
        let alice = Name::new("alice").unwrap();
        let mut e = event(seq, Kind::Note, &[]);
        e.from = Address::senior(&alice);
        e.meta.insert(
            meta::EXECUTION_AUTH.into(),
            ExecutionAuthPayload {
                authorized_by: alice,
                mode: ExecutionAuthMode::Direct,
                note: None,
                target_event_id: Some(root.id.clone()),
            }
            .value(),
        );
        e
    }

    fn state(events: &[Event]) -> Option<ExecutionState> {
        request(events, Seq(1), None, Locale::En).map(|r| r.state)
    }

    #[test]
    fn an_ended_personal_request_no_longer_reads_as_authorized() {
        let mut root = event(1, Kind::Request, &["codex"]);
        root.meta.insert(
            meta::EXECUTION_AUTH.into(),
            ExecutionAuthPayload {
                authorized_by: Name::new("alice").unwrap(),
                mode: ExecutionAuthMode::PersonalSecretary {
                    secretary: "lead".parse().unwrap(),
                    grant_id: EventId::new(),
                    slot: 0,
                },
                note: None,
                target_event_id: None,
            }
            .value(),
        );
        assert_eq!(
            state(std::slice::from_ref(&root)),
            Some(ExecutionState::Authorized)
        );
        let mut note = event(2, Kind::Note, &[]);
        note.thread = Some(root.seq);
        note.meta
            .insert(DELEGATION_REVOKED.into(), serde_json::json!(root.id));
        assert_eq!(state(&[root, note]), Some(ExecutionState::Revoked));
    }

    #[test]
    fn only_a_request_or_forward_to_one_senator_is_decided() {
        let root = event(1, Kind::Request, &["codex"]);
        let shown = request(std::slice::from_ref(&root), Seq(1), None, Locale::En).unwrap();
        assert_eq!(shown.state, ExecutionState::Pending);
        assert_eq!(shown.scope, "Write the exporter");
        assert_eq!(shown.requester, "[senator::lead]");
        assert_eq!(shown.destination, "[senator::codex]");
        assert_eq!(shown.parent, None);

        assert_eq!(state(&[event(1, Kind::Question, &["codex"])]), None);
        let mut forward = event(1, Kind::Question, &["codex"]);
        forward
            .meta
            .insert(meta::THREAD_FORWARD.into(), serde_json::json!({}));
        assert_eq!(state(&[forward]), Some(ExecutionState::Pending));
        assert_eq!(
            state(&[event(1, Kind::Request, &["codex", "claude"])]),
            None
        );
        let mut to_chair = event(1, Kind::Request, &[]);
        to_chair.to = vec![Address::Chair];
        assert_eq!(state(&[to_chair]), None);
        let mut hosted = event(1, Kind::Request, &["codex"]);
        hosted
            .meta
            .insert(meta::HOSTED_APPROVAL.into(), serde_json::json!(true));
        assert_eq!(state(&[hosted]), None);
    }

    #[test]
    fn a_decision_or_close_ends_pending_and_any_carried_authorization_fails_closed() {
        let root = event(1, Kind::Request, &["codex"]);
        assert_eq!(
            state(&[root.clone(), grant(&root, 2)]),
            Some(ExecutionState::Authorized)
        );
        let mut refusal = event(2, Kind::Note, &[]);
        refusal
            .meta
            .insert(meta::EXECUTION_REFUSED.into(), serde_json::json!(root.id));
        assert_eq!(
            state(&[root.clone(), refusal]),
            Some(ExecutionState::Refused)
        );
        let mut close = event(2, Kind::Status, &[]);
        close.meta.insert(
            StatusPayload::META_KEY.into(),
            StatusPayload::new(StatusState::Archived).value(),
        );
        assert_eq!(
            state(&[root.clone(), close.clone()]),
            Some(ExecutionState::Closed)
        );
        // A grant written by someone it does not name is not a decision.
        let mut forged = grant(&root, 3);
        forged.from = senator("lead");
        assert_eq!(
            state(&[root.clone(), forged]),
            Some(ExecutionState::Pending)
        );
        // Preserve unknown stamps for display without authorizing work.
        let mut carried = root;
        carried.meta.insert(
            meta::EXECUTION_AUTH.into(),
            serde_json::json!({ "authorized_by":"alice","mode": { "kind": "from-the-future" } }),
        );
        assert_eq!(
            state(std::slice::from_ref(&carried)),
            Some(ExecutionState::Pending)
        );
        assert_eq!(
            crate::reads::thread_event(&carried, None, Locale::En)
                .execution_auth_mode
                .as_deref(),
            Some("unknown")
        );
    }

    #[test]
    fn a_parent_record_shows_when_whole_and_its_revocation_reads_from_the_parent() {
        let mut root = event(1, Kind::Request, &["codex"]);
        root.meta.insert(
            DELEGATION.into(),
            serde_json::json!({
                "parent": 7, "parent_id": "x", "scope": "export/csv",
                "expires_at": "2026-12-31T00:00:00Z", "unknown": 1,
            }),
        );
        let shown = request(std::slice::from_ref(&root), Seq(1), None, Locale::En).unwrap();
        let parent = shown.parent.unwrap();
        assert_eq!((parent.seq, parent.scope.as_str()), (7, "export/csv"));

        let mut partial = root.clone();
        partial
            .meta
            .insert(DELEGATION.into(), serde_json::json!({ "parent": 7 }));
        let shown = request(&[partial], Seq(1), None, Locale::En).unwrap();
        assert_eq!(shown.parent, None, "an incomplete record shows nothing");

        root.meta.insert(
            meta::EXECUTION_AUTH.into(),
            serde_json::json!({ "authorized_by": "alice", "mode": { "kind": "delegated","parent":7,"slot":0,"worker":"codex","command_id":senate_core::EventId::new(), "grant_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV" } }),
        );
        let reply = ThreadReply {
            handoff: None,
            committee: root.committee.clone(),
            root: Seq(1),
            events: vec![root.clone()],
        };
        assert_eq!(parent_to_check(&reply), Some(Seq(7)));
        let mut revocation = event(9, Kind::Note, &[]);
        revocation.meta.insert(
            DELEGATION_REVOKED.into(),
            serde_json::json!("01ARZ3NDEKTSV4RRFFQ69G5FAV"),
        );
        let other = {
            let mut e = revocation.clone();
            e.meta
                .insert(DELEGATION_REVOKED.into(), serde_json::json!("g2"));
            e
        };
        let at = |parent: &[Event]| {
            request(
                std::slice::from_ref(&root),
                Seq(1),
                Some(parent),
                Locale::En,
            )
            .unwrap()
            .state
        };
        assert_eq!(at(&[other]), ExecutionState::Authorized);
        assert_eq!(at(&[revocation]), ExecutionState::Revoked);
    }

    #[test]
    fn a_budget_counts_only_its_own_grant_and_an_unreadable_one_shows_nothing() {
        let root = event(1, Kind::Request, &["claude"]);
        let mut grant = grant(&root, 2);
        grant.meta.insert(
            DELEGATION_BUDGET.into(),
            serde_json::json!({ "limit": 3, "expires_at": "2026-12-31T00:00:00Z" }),
        );
        let usage = |seq, grant_id: &str, used| {
            let mut e = event(seq, Kind::Note, &[]);
            e.meta.insert(
                DELEGATION_USAGE.into(),
                serde_json::json!({ "grant_id": grant_id, "child": 9, "worker": "codex",
                    "slot": 0, "used": used, "remaining": 3 - used }),
            );
            e
        };
        let id = grant.id.to_string();
        let events = [
            root.clone(),
            grant.clone(),
            usage(3, &id, 1),
            usage(4, "other", 2),
        ];
        let shown = budget(&events).unwrap();
        assert_eq!((shown.limit, shown.used, shown.remaining), (3, 1, 2));
        assert_eq!(shown.children.len(), 1);
        assert!(!shown.revoked);

        grant.meta.insert(
            DELEGATION_BUDGET.into(),
            serde_json::json!({ "limit": "many" }),
        );
        assert_eq!(budget(&[root, grant]), None);
    }
}
