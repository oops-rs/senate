//! Single-recipient approvals in a person's one-to-one chat with the bot.
//!
//! An approval that waits on one person alone (a task thread parked on
//! them, a work order or other action they asked for and must confirm) is
//! also offered to that person privately ([`ChatSurface::post_direct`](senate_core::ChatSurface::post_direct)),
//! when the roster gives them exactly one account on the platform. Nothing
//! falls back to a group: a surface that cannot post privately, an
//! unreachable gateway, or a person with no or several accounts leaves the
//! item where it already is (the thread, Senate.app, the desk). Decisions
//! a group makes (an agent's proposal, an agreement) never come here.
//!
//! A task thread put to a child Senate's office, which that office parked
//! on the person (an escalation passed up from the child), is offered the
//! same way and stays as binary: their yes is their go-ahead to the child
//! in the thread (no agent here is looked up or handed anything; one for
//! each time the child parks the thread on them, keyed to that
//! escalation), their no closes the thread. The child's uplink brings
//! either down to the seat that waits on it.
//!
//! # The binding
//!
//! Each direct post is bound, durably ([`Hub::registry`](senate_core::Hub::registry)), by its
//! `(platform, message_ref)` to what it asks: the committee and thread,
//! the kind of action and its exact identity (the escalation in force, or
//! the restatement), the one person whose reply counts, and when it
//! expires: the earlier of the action's own deadline and 24 hours after the
//! post. Only a reply to that very post, from that person
//! ([`Roster::by_account`](senate_core::Roster::by_account)), is read; any
//! other direct message is nobody's approval.
//!
//! # Crash-safe order
//!
//! A binding is `open`, then `accepted`, then `committed`:
//!
//! 1. A valid yes or no (right person, in time, the exact action still
//!    waiting, no decision landed) is first stored as `accepted`, with the
//!    event id the decision is appended under. That id is the one every
//!    other way of deciding uses (a hand-off in the thread or Senate.app
//!    is `approve`'s), so whichever lands first is stored once.
//! 2. The decision is appended.
//! 3. Only then is it stored as `committed`, and acknowledged privately
//!    (an idempotent post: its operation id is the binding's).
//!
//! At start the Speaker finishes what a restart interrupted: an `accepted`
//! binding is checked again against the log and the live rules and
//! appended (idempotently: an append that already landed is found and not
//! repeated), or put back to `open` with a private note when the rules no
//! longer allow it; a `committed` one whose acknowledgement never went out
//! is acknowledged.
//!
//! A restated action lives in this process only (see the `engine` docs), so
//! an `accepted` confirmation of one cannot be finished after a restart:
//! the person is told and asks again. A work order's root, which the log
//! keeps, is found there and counts as done.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use senate_core::{
    Address, CommitteeId, DirectReply, Event, EventId, HubError, Kind, Name, NewEvent, SenatorName,
    Seq, StatusPayload, StatusState, TaskBoard,
};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use super::tasks::{approve_id, child_approve_id, child_desk};
use super::{Engine, Origin, Pending, PendingAction, Stall, derived_event_id, meta, render};
use crate::syntax::{Confirmation, confirmation};

/// Where bindings are kept in the hub's registry.
pub(crate) const REGISTRY_PREFIX: &str = "speaker:direct-approval:v1:";
/// No binding stays answerable longer than this after its post.
pub(crate) const MAX_WINDOW: ChronoDuration = ChronoDuration::hours(24);
/// A finished or long-expired binding is forgotten this long after it ended.
const KEEP: ChronoDuration = ChronoDuration::days(7);

/// What a direct post asks the person to decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ActionKind {
    /// Hand a task thread parked on them to their agent (or decline it).
    TaskApprove,
    /// Start a work run they asked for.
    WorkConfirm,
    /// Any other restated action they asked for.
    ActionConfirm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DirectOutcome {
    Confirm,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum BindingState {
    Open,
    Accepted {
        outcome: DirectOutcome,
        event_id: EventId,
        accepted_at: DateTime<Utc>,
        /// The agent an approval hands the thread to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<SenatorName>,
    },
    Committed {
        outcome: DirectOutcome,
        event_id: EventId,
        accepted_at: DateTime<Utc>,
        committed_at: DateTime<Utc>,
        /// The private acknowledgement, fixed when committed so a resend
        /// is the same post.
        ack: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        acked_at: Option<DateTime<Utc>>,
    },
}

/// One direct post and what it asks, as kept in the registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DirectApprovalBinding {
    pub(crate) platform: String,
    pub(crate) message_ref: String,
    /// The person's platform user id: where acknowledgements go.
    pub(crate) user: String,
    pub(crate) committee: CommitteeId,
    /// The thread's root (a task), or the chat that asked (an action).
    pub(crate) thread: Seq,
    pub(crate) action_kind: ActionKind,
    /// The exact action: `escalation:<seq>` of the status that parked the
    /// thread, or `restatement:<ref>` of the restatement posted.
    pub(crate) action_id: String,
    pub(crate) expected_principal: Name,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) expires_at: DateTime<Utc>,
    #[serde(flatten)]
    pub(crate) state: BindingState,
}

/// The registry key of the binding of one direct post.
pub(crate) fn binding_key(platform: &str, message_ref: &str) -> String {
    let digest = derived_event_id(&["direct-approval", platform, message_ref]);
    format!("{REGISTRY_PREFIX}{digest}")
}

/// When a binding made at `created_at` stops being answerable: the
/// action's own deadline when it has one, and never later than
/// [`MAX_WINDOW`] after the post.
pub(crate) fn expires_at(
    created_at: DateTime<Utc>,
    deadline: Option<DateTime<Utc>>,
) -> DateTime<Utc> {
    let cap = created_at + MAX_WINDOW;
    deadline.map_or(cap, |deadline| deadline.min(cap))
}

/// The action id of a task thread parked by the status at `seq`.
fn escalation_action(seq: Seq) -> String {
    format!("escalation:{seq}")
}

fn restatement_action(confirm_ref: &str) -> String {
    format!("restatement:{confirm_ref}")
}

/// The id a person's decline of task thread `root` is appended under.
pub(super) fn decline_id(committee: &CommitteeId, root: Seq) -> EventId {
    derived_event_id(&["decline", committee.as_str(), &root.to_string()])
}

/// The trigger a restated action runs under, whoever confirms it and
/// wherever: the chat that asked.
pub(super) fn action_trigger(committee: &CommitteeId, origin: Seq) -> String {
    format!("{committee}:{origin}")
}

/// The decision id of a confirmed or cancelled restated action. A work
/// order's is its root's.
fn action_event_id(
    committee: &CommitteeId,
    origin: Seq,
    action: Option<&PendingAction>,
    outcome: DirectOutcome,
) -> EventId {
    match (outcome, action) {
        (DirectOutcome::Confirm, Some(PendingAction::Work { run, .. })) => {
            derived_event_id(&["work", committee.as_str(), &run.run_id.to_string()])
        }
        (DirectOutcome::Confirm, _) => {
            derived_event_id(&["confirm", committee.as_str(), &origin.to_string()])
        }
        (DirectOutcome::Cancel, _) => {
            derived_event_id(&["cancel", committee.as_str(), &origin.to_string()])
        }
    }
}

/// Where a task approval stands against the log and the thread's state.
enum Check {
    /// Waiting on exactly this decision, which is appended under this id;
    /// an approval goes to `agent`.
    Proceed(EventId, Option<SenatorName>),
    /// This very decision is already in the log.
    Landed,
    /// The other decision is already in the log.
    Opposite,
    /// The thread no longer waits on this person for this escalation.
    Drift,
    /// An approval cannot tell which of the person's agents.
    ChooseAgent,
}

impl Engine {
    // ----- offers ---------------------------------------------------------------

    /// Whether the hub has a registry, where bindings (and the presence
    /// card's ref) are kept. Asked once.
    pub(super) async fn has_registry(&mut self) -> bool {
        if let Some(known) = self.registry {
            return known;
        }
        let known = match self.hub.registry(REGISTRY_PREFIX).await {
            Ok(_) => true,
            Err(error) => {
                debug!(%error, "the hub keeps no registry; no direct approvals are offered");
                false
            }
        };
        self.registry = Some(known);
        known
    }

    /// The one account `person` has on this platform, if exactly one.
    fn direct_user(&self, person: &Name) -> Option<String> {
        let platform = self.surface.platform();
        let principal = self.roster.principal(person)?;
        if !principal.kind.is_person() {
            return None;
        }
        let mut ids = principal.account_ids(platform);
        let (Some(id), None) = (ids.next(), ids.next()) else {
            debug!(%person, "no single account on this platform; no direct prompt");
            return None;
        };
        Some(id.to_owned())
    }

    /// Post `text` to `user` privately. Any failure is logged and nothing
    /// is posted anywhere else.
    async fn post_direct(
        &self,
        committee: Option<&CommitteeId>,
        user: &str,
        text: &str,
        operation_id: &str,
    ) -> Option<String> {
        let text = self.seat_names().display(committee, text);
        let call = self.surface.post_direct(user, &text, operation_id);
        match tokio::time::timeout(super::POST_TIMEOUT, call).await {
            Ok(Ok(posted)) => Some(posted.message_ref),
            Ok(Err(error)) => {
                debug!(%error, "no direct post; the item waits where it is");
                None
            }
            Err(_) => {
                debug!("no answer to a direct post; the item waits where it is");
                None
            }
        }
    }

    /// Post a prompt and bind it. A binding that cannot be stored stalls,
    /// so the post is retried under the same operation id (and bound then).
    async fn offer_direct(
        &mut self,
        mut binding: DirectApprovalBinding,
        text: &str,
        operation_id: &str,
    ) -> Result<(), Stall> {
        if !self.has_registry().await {
            return Ok(());
        }
        let Some(message_ref) = self
            .post_direct(Some(&binding.committee), &binding.user, text, operation_id)
            .await
        else {
            return Ok(());
        };
        binding.message_ref = message_ref;
        let key = binding_key(&binding.platform, &binding.message_ref);
        if self.load_binding(&key).await?.is_some() {
            // A replayed post: its binding may have moved on.
            return Ok(());
        }
        self.save_binding(&key, &binding).await
    }

    /// A task thread parked on `person` by the status `event`: offer them
    /// its approval privately.
    pub(super) async fn offer_task_approval(
        &mut self,
        event: &Event,
        root: Seq,
        person: &Name,
        reason: &str,
    ) -> Result<(), Stall> {
        let Some(user) = self.direct_user(person) else {
            return Ok(());
        };
        let title = self
            .committees
            .get(&event.committee)
            .and_then(|state| state.board.get(root))
            .map(|thread| thread.title.clone())
            .unwrap_or_default();
        let l = self.locale(&event.committee);
        let child = self
            .committees
            .get(&event.committee)
            .and_then(|state| state.board.get(root))
            .and_then(|thread| match thread.to.as_slice() {
                [to] if to.as_child().is_some() => Some(to.clone()),
                _ => None,
            });
        let text = match &child {
            Some(child) => {
                render::direct_child_prompt(l, &event.committee, root, &title, reason, child)
            }
            None => render::direct_task_prompt(l, &event.committee, root, &title, reason),
        };
        let operation_id = self.op_id(&event.committee, event.seq, &format!("dm#{person}"))?;
        let now = Utc::now();
        let binding = DirectApprovalBinding {
            platform: self.surface.platform().to_owned(),
            message_ref: String::new(),
            user,
            committee: event.committee.clone(),
            thread: root,
            action_kind: ActionKind::TaskApprove,
            action_id: escalation_action(event.seq),
            expected_principal: person.clone(),
            created_at: now,
            expires_at: expires_at(now, None),
            state: BindingState::Open,
        };
        self.offer_direct(binding, &text, &operation_id).await
    }

    /// A restated action awaiting the yes of the person who asked, in a
    /// bound committee: offer it to them privately as well.
    pub(super) async fn offer_action_confirmation(
        &mut self,
        pending: &Pending,
        restated: &str,
    ) -> Result<(), Stall> {
        let Origin::Bound { committee, seq } = &pending.origin else {
            return Ok(());
        };
        if pending.agent_plan || pending.actions.len() != 1 {
            return Ok(());
        }
        let Some(person) = self.person_of(&pending.requester) else {
            return Ok(());
        };
        let Some(user) = self.direct_user(&person) else {
            return Ok(());
        };
        let kind = match &pending.actions[0] {
            PendingAction::Work { .. } => ActionKind::WorkConfirm,
            _ => ActionKind::ActionConfirm,
        };
        let l = self.locale(committee);
        let text = render::direct_action_prompt(l, committee, restated);
        let operation_id = self.op_id(committee, *seq, &format!("dm#confirm-{person}"))?;
        let now = Utc::now();
        let ttl = ChronoDuration::from_std(self.confirmation_ttl).unwrap_or(MAX_WINDOW);
        let binding = DirectApprovalBinding {
            platform: self.surface.platform().to_owned(),
            message_ref: String::new(),
            user,
            committee: committee.clone(),
            thread: *seq,
            action_kind: kind,
            action_id: restatement_action(&pending.confirm_ref),
            expected_principal: person,
            created_at: now,
            expires_at: expires_at(now, Some(now + ttl)),
            state: BindingState::Open,
        };
        self.offer_direct(binding, &text, &operation_id).await
    }

    // ----- the registry -----------------------------------------------------------

    async fn load_binding(&self, key: &str) -> Result<Option<DirectApprovalBinding>, Stall> {
        let entries = self.hub.registry(key).await?;
        let Some((_, value)) = entries.into_iter().find(|(k, _)| k == key) else {
            return Ok(None);
        };
        match serde_json::from_value(value) {
            Ok(binding) => Ok(Some(binding)),
            Err(error) => {
                warn!(%key, %error, "an unreadable direct-approval binding; ignored");
                Ok(None)
            }
        }
    }

    async fn save_binding(&self, key: &str, binding: &DirectApprovalBinding) -> Result<(), Stall> {
        let value = serde_json::to_value(binding).map_err(|error| {
            Stall::Hub(HubError::Rejected(format!(
                "binding not serializable: {error}"
            )))
        })?;
        self.hub.put_registry(key, Some(value)).await?;
        Ok(())
    }

    // ----- replies ------------------------------------------------------------------

    pub(crate) async fn on_direct(&mut self, reply: DirectReply) {
        if let Err(stall) = self.handle_direct(reply).await {
            warn!(error = %stall, "could not finish a direct reply; it is finished at the next start");
        }
    }

    async fn handle_direct(&mut self, reply: DirectReply) -> Result<(), Stall> {
        self.sync_roster().await;
        if reply.platform != self.surface.platform() {
            return Ok(());
        }
        let key = binding_key(&reply.platform, &reply.reply_to);
        let Some(binding) = self.load_binding(&key).await? else {
            debug!("a direct message that answers no approval; ignored");
            return Ok(());
        };
        let l = self.locale(&binding.committee);
        let refusal_op = format!(
            "senate:direct-reply:{}:{}",
            reply.platform, reply.message_ref
        );
        if !self.is_expected_sender(&binding, &reply) {
            // Fail closed, and leave the binding as it is.
            self.post_direct(
                Some(&binding.committee),
                &reply.sender_id,
                &render::direct_not_yours(l),
                &refusal_op,
            )
            .await;
            return Ok(());
        }
        match &binding.state {
            BindingState::Open => {}
            BindingState::Accepted { .. } => return self.commit_direct(&key, binding).await,
            BindingState::Committed { .. } => {
                let text = render::direct_already_handled(l);
                self.post_direct(Some(&binding.committee), &binding.user, &text, &refusal_op)
                    .await;
                return self.ack_direct(&key, binding).await;
            }
        }
        if Utc::now() > binding.expires_at {
            self.post_direct(
                Some(&binding.committee),
                &binding.user,
                &render::direct_expired(l),
                &refusal_op,
            )
            .await;
            return Ok(());
        }
        let outcome = match confirmation(&reply.text, &self.config.bot_name) {
            Confirmation::Yes => DirectOutcome::Confirm,
            Confirmation::No => DirectOutcome::Cancel,
            Confirmation::Unclear => {
                self.post_direct(
                    Some(&binding.committee),
                    &binding.user,
                    &render::direct_help(l),
                    &refusal_op,
                )
                .await;
                return Ok(());
            }
        };
        let accepted = match binding.action_kind {
            ActionKind::TaskApprove => match self.check_task(&binding, outcome).await? {
                Check::Proceed(id, agent) => Some((id, agent)),
                other => {
                    let text = check_text(l, &other);
                    self.post_direct(Some(&binding.committee), &binding.user, &text, &refusal_op)
                        .await;
                    None
                }
            },
            ActionKind::WorkConfirm | ActionKind::ActionConfirm => {
                match self.pending_of(&binding) {
                    Some(index) => {
                        let action = self.pending[index].actions.first();
                        let id =
                            action_event_id(&binding.committee, binding.thread, action, outcome);
                        Some((id, None))
                    }
                    None => {
                        let text = match self.action_landed(&binding).await? {
                            true => render::direct_already_handled(l),
                            false => render::direct_no_longer_waiting(l),
                        };
                        self.post_direct(
                            Some(&binding.committee),
                            &binding.user,
                            &text,
                            &refusal_op,
                        )
                        .await;
                        None
                    }
                }
            }
        };
        let Some((event_id, agent)) = accepted else {
            return Ok(());
        };
        let mut binding = binding;
        binding.state = BindingState::Accepted {
            outcome,
            event_id,
            accepted_at: Utc::now(),
            agent,
        };
        // Stored before anything is appended: a crash from here on is
        // finished at the next start.
        self.save_binding(&key, &binding).await?;
        self.commit_direct(&key, binding).await
    }

    /// Whether `reply` comes from the one person the binding waits on, as
    /// the roster knows their account now. A guest never is.
    fn is_expected_sender(&self, binding: &DirectApprovalBinding, reply: &DirectReply) -> bool {
        let Some(principal) = self.roster.by_account(&reply.platform, &reply.sender_id) else {
            return false;
        };
        principal.kind.is_person()
            && principal.handle == binding.expected_principal
            && reply.sender == Address::senior(&binding.expected_principal)
            && reply.sender.may_change_state()
    }

    // ----- task approvals ---------------------------------------------------------------

    /// Read the thread from the log, not from what this process has
    /// folded so far: another way of deciding may have landed meanwhile.
    async fn check_task(
        &self,
        binding: &DirectApprovalBinding,
        outcome: DirectOutcome,
    ) -> Result<Check, Stall> {
        let events = self.hub.thread(&binding.committee, binding.thread).await?;
        // Put to a child Senate's office: the approval goes back to it,
        // one for each time it parks the thread on the person (an agent
        // here is handed a thread once).
        let child = events
            .first()
            .is_some_and(|root| root.seq == binding.thread && child_desk(root).is_some());
        let approved = if child {
            child_approve_id(&binding.committee, binding.thread, &binding.action_id)
        } else {
            approve_id(&binding.committee, binding.thread)
        };
        let declined = decline_id(&binding.committee, binding.thread);
        let has = |id: &EventId| events.iter().any(|e| &e.id == id);
        match (outcome, has(&approved), has(&declined)) {
            (DirectOutcome::Confirm, true, _) | (DirectOutcome::Cancel, _, true) => {
                return Ok(Check::Landed);
            }
            (DirectOutcome::Confirm, _, true) | (DirectOutcome::Cancel, true, _) => {
                return Ok(Check::Opposite);
            }
            _ => {}
        }
        let mut board = TaskBoard::new(self.roster.people());
        for event in &events {
            board.observe(event);
        }
        let Some(thread) = board.get(binding.thread) else {
            return Ok(Check::Drift);
        };
        let waiting = thread.state == StatusState::Suspended
            && thread.takeover.is_none()
            && !thread.answered
            && thread.escalation.as_ref().is_some_and(|escalation| {
                escalation.to == binding.expected_principal
                    && escalation_action(escalation.seq) == binding.action_id
            });
        if !waiting {
            return Ok(Check::Drift);
        }
        if outcome == DirectOutcome::Cancel {
            return Ok(Check::Proceed(declined, None));
        }
        // No agent here is chosen for what goes back to a child Senate.
        if child {
            return Ok(Check::Proceed(approved, None));
        }
        let person = &binding.expected_principal;
        let theirs: Vec<SenatorName> = self.roster.agents_of(person).into_iter().cloned().collect();
        let in_root: Vec<SenatorName> = thread
            .agents()
            .filter(|a| theirs.contains(a))
            .cloned()
            .collect();
        let candidates = if in_root.is_empty() { theirs } else { in_root };
        Ok(match candidates.as_slice() {
            [agent] => Check::Proceed(approved, Some(agent.clone())),
            _ => Check::ChooseAgent,
        })
    }

    /// Append an accepted decision (idempotently), store it as committed,
    /// and acknowledge it. Checked again first: after a restart this is
    /// where an interrupted acceptance is finished, or refused.
    async fn commit_direct(
        &mut self,
        key: &str,
        binding: DirectApprovalBinding,
    ) -> Result<(), Stall> {
        let BindingState::Accepted {
            outcome,
            event_id,
            accepted_at,
            agent,
        } = binding.state.clone()
        else {
            return Ok(());
        };
        let l = self.locale(&binding.committee);
        let ack = match binding.action_kind {
            ActionKind::TaskApprove => {
                match self.check_task(&binding, outcome).await? {
                    Check::Landed | Check::Proceed(..) => {}
                    other => return self.reopen(key, binding, &check_text(l, &other)).await,
                }
                match outcome {
                    DirectOutcome::Confirm => {
                        let Some(root) = self.hub.get(&binding.committee, binding.thread).await?
                        else {
                            let text = render::direct_no_longer_waiting(l);
                            return self.reopen(key, binding, &text).await;
                        };
                        let by = Address::senior(&binding.expected_principal);
                        let (approval, processing, ack) = if let Some(child) =
                            child_desk(&root).cloned()
                        {
                            // The child's own thread: their yes goes
                            // back to it, in the thread.
                            let (approval, processing) =
                                self.child_approval_events(&root, &by, &child, &binding.action_id);
                            let ack = render::direct_child_approved(l, &child);
                            (approval, processing, ack)
                        } else if let Some(agent) = agent {
                            let agent = Address::senator(&agent);
                            let (task, processing) =
                                self.approval_events(&root, &by, &agent, None, None);
                            (task, processing, render::handed_off(l, &agent))
                        } else {
                            let text = render::direct_choose_agent(l);
                            return self.reopen(key, binding, &text).await;
                        };
                        // Both ids are the thread's: whatever landed already
                        // is found, not written twice.
                        if self.append(approval).await?.is_none() {
                            // The log refused it for good: nothing landed.
                            let text = render::direct_no_longer_waiting(l);
                            return self.reopen(key, binding, &text).await;
                        }
                        self.append(processing).await?;
                        ack
                    }
                    DirectOutcome::Cancel => {
                        if self.append(self.decline_event(&binding)).await?.is_none() {
                            let text = render::direct_no_longer_waiting(l);
                            return self.reopen(key, binding, &text).await;
                        }
                        render::direct_declined(l)
                    }
                }
            }
            ActionKind::WorkConfirm | ActionKind::ActionConfirm => {
                match self.run_confirmed_action(&binding, outcome).await? {
                    Some(text) => text,
                    None if self.action_landed(&binding).await? => {
                        render::direct_already_handled(l)
                    }
                    None => {
                        let text = render::direct_interrupted(l);
                        return self.reopen(key, binding, &text).await;
                    }
                }
            }
        };
        let mut binding = binding;
        binding.state = BindingState::Committed {
            outcome,
            event_id,
            accepted_at,
            committed_at: Utc::now(),
            ack,
            acked_at: None,
        };
        self.save_binding(key, &binding).await?;
        self.ack_direct(key, binding).await
    }

    /// The person declines: the thread is closed, said by the Speaker on
    /// their behalf.
    fn decline_event(&self, binding: &DirectApprovalBinding) -> NewEvent {
        let l = self.locale(&binding.committee);
        let by = Address::senior(&binding.expected_principal);
        let reason = render::direct_decline_reason(l, &by);
        let mut status = StatusPayload::new(StatusState::Archived);
        status.reason = Some(reason.clone());
        NewEvent::new(
            binding.committee.clone(),
            Kind::Status,
            Address::Speaker,
            reason,
        )
        .with_id(decline_id(&binding.committee, binding.thread))
        .on_behalf_of(by)
        .in_thread(binding.thread)
        .with_meta(meta::STATUS, status.value())
    }

    /// An accepted decision the rules no longer allow: back to `open`
    /// (nothing was appended for it), and the person is told why.
    async fn reopen(
        &mut self,
        key: &str,
        mut binding: DirectApprovalBinding,
        text: &str,
    ) -> Result<(), Stall> {
        let accepted_at = match &binding.state {
            BindingState::Accepted { accepted_at, .. } => *accepted_at,
            _ => binding.created_at,
        };
        binding.state = BindingState::Open;
        self.save_binding(key, &binding).await?;
        let operation_id = format!(
            "senate:direct-refused:{key}:{}",
            accepted_at.timestamp_micros()
        );
        self.post_direct(Some(&binding.committee), &binding.user, text, &operation_id)
            .await;
        Ok(())
    }

    /// Send a committed binding's acknowledgement, once: its operation id
    /// is the binding's, so a resend is a duplicate on the platform.
    async fn ack_direct(
        &mut self,
        key: &str,
        mut binding: DirectApprovalBinding,
    ) -> Result<(), Stall> {
        let BindingState::Committed { ack, acked_at, .. } = &mut binding.state else {
            return Ok(());
        };
        let operation_id = format!("senate:direct-ack:{key}");
        let Some(_) = self
            .post_direct(Some(&binding.committee), &binding.user, ack, &operation_id)
            .await
        else {
            // Tried again at the next start, or on the person's next reply.
            return Ok(());
        };
        if acked_at.is_none() {
            *acked_at = Some(Utc::now());
            self.save_binding(key, &binding).await?;
        }
        Ok(())
    }

    // ----- restated actions --------------------------------------------------------------

    /// The restatement this binding confirms, still waiting in this process
    /// on the person who asked.
    fn pending_of(&mut self, binding: &DirectApprovalBinding) -> Option<usize> {
        self.purge_expired();
        let requester = Address::senior(&binding.expected_principal);
        self.pending.iter().position(|pending| {
            restatement_action(&pending.confirm_ref) == binding.action_id
                && pending.requester == requester
                && matches!(&pending.origin, Origin::Bound { committee, seq }
                    if *committee == binding.committee && *seq == binding.thread)
        })
    }

    /// Confirm or cancel the restated action, as a yes or no in its thread
    /// would. `None` when it no longer waits in this process.
    async fn run_confirmed_action(
        &mut self,
        binding: &DirectApprovalBinding,
        outcome: DirectOutcome,
    ) -> Result<Option<String>, Stall> {
        let Some(index) = self.pending_of(binding) else {
            return Ok(None);
        };
        let pending = self.pending[index].clone();
        let l = self.locale(&binding.committee);
        let text = match outcome {
            DirectOutcome::Confirm => {
                let trigger = action_trigger(&binding.committee, binding.thread);
                self.execute_pending(index, &pending, &trigger).await?
            }
            DirectOutcome::Cancel => render::cancelled(l),
        };
        self.pending
            .retain(|p| p.confirm_ref != pending.confirm_ref);
        Ok(Some(if text.is_empty() {
            render::direct_confirmed(l)
        } else {
            text
        }))
    }

    /// Whether a confirmed work order's root is in the log: the one
    /// restated action whose outcome outlives this process.
    async fn action_landed(&self, binding: &DirectApprovalBinding) -> Result<bool, Stall> {
        let BindingState::Accepted {
            outcome: DirectOutcome::Confirm,
            event_id,
            ..
        } = &binding.state
        else {
            return Ok(false);
        };
        if binding.action_kind != ActionKind::WorkConfirm {
            return Ok(false);
        }
        let mut after = binding.thread;
        loop {
            let page = self.hub.read(&binding.committee, after, 500).await?;
            let Some(last) = page.last() else {
                return Ok(false);
            };
            if page.iter().any(|e| &e.id == event_id) {
                return Ok(true);
            }
            after = last.seq;
        }
    }

    // ----- restart ------------------------------------------------------------------------

    /// Finish what a restart interrupted: commit (or refuse) every
    /// `accepted` binding, acknowledge every `committed` one that was not,
    /// and forget the ones long over.
    pub(crate) async fn reconcile_direct(&mut self) {
        if !self.has_registry().await {
            return;
        }
        self.sync_roster().await;
        let entries = match self.hub.registry(REGISTRY_PREFIX).await {
            Ok(entries) => entries,
            Err(error) => {
                warn!(%error, "cannot read direct approvals to finish them");
                return;
            }
        };
        let now = Utc::now();
        for (key, value) in entries {
            let binding: DirectApprovalBinding = match serde_json::from_value(value) {
                Ok(binding) => binding,
                Err(error) => {
                    warn!(%key, %error, "an unreadable direct-approval binding; ignored");
                    continue;
                }
            };
            let result = match &binding.state {
                BindingState::Accepted { .. } => self.commit_direct(&key, binding).await,
                BindingState::Committed { acked_at: None, .. } => {
                    self.ack_direct(&key, binding).await
                }
                BindingState::Committed {
                    acked_at: Some(at), ..
                } if *at + KEEP < now => self.forget(&key).await,
                BindingState::Open if binding.expires_at + KEEP < now => self.forget(&key).await,
                _ => Ok(()),
            };
            if let Err(stall) = result {
                warn!(%key, error = %stall, "could not finish a direct approval");
            }
        }
    }

    async fn forget(&self, key: &str) -> Result<(), Stall> {
        self.hub.put_registry(key, None).await?;
        Ok(())
    }
}

fn check_text(l: senate_core::Locale, check: &Check) -> String {
    match check {
        Check::Landed => render::direct_already_handled(l),
        Check::Opposite => render::direct_opposite(l),
        Check::ChooseAgent => render::direct_choose_agent(l),
        Check::Drift | Check::Proceed(..) => render::direct_no_longer_waiting(l),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_binding_expires_at_the_earlier_of_its_deadline_and_a_day() {
        let now = Utc::now();
        assert_eq!(expires_at(now, None), now + MAX_WINDOW);
        let soon = now + ChronoDuration::minutes(10);
        assert_eq!(expires_at(now, Some(soon)), soon);
        let later = now + ChronoDuration::days(3);
        assert_eq!(expires_at(now, Some(later)), now + MAX_WINDOW);
    }

    #[test]
    fn a_binding_round_trips_with_its_state_tagged() {
        let now = Utc::now();
        let binding = DirectApprovalBinding {
            platform: "chat".into(),
            message_ref: "dm-1".into(),
            user: "u_alice".into(),
            committee: CommitteeId::new("refund-v2").unwrap(),
            thread: Seq(3),
            action_kind: ActionKind::TaskApprove,
            action_id: escalation_action(Seq(5)),
            expected_principal: Name::new("alice").unwrap(),
            created_at: now,
            expires_at: expires_at(now, None),
            state: BindingState::Accepted {
                outcome: DirectOutcome::Confirm,
                event_id: EventId::new(),
                accepted_at: now,
                agent: Some("claude".parse().unwrap()),
            },
        };
        let value = serde_json::to_value(&binding).unwrap();
        assert_eq!(value["state"], "accepted");
        assert_eq!(value["action_kind"], "task_approve");
        let back: DirectApprovalBinding = serde_json::from_value(value).unwrap();
        assert_eq!(back, binding);
        assert_ne!(binding_key("chat", "dm-1"), binding_key("chat", "dm-2"));
        assert!(binding_key("chat", "dm-1").starts_with(REGISTRY_PREFIX));
    }
}
