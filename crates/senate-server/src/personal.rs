//! The control plane's personal desk over the kernel's `SecretaryGrant`.
//!
//! The kernel decides authority at every dispatch and permit. This side
//! keeps what the kernel does not offer in public: which terms the person
//! confirmed, how far each line got, and which operation owns which slot.
//! It lives in the log's own store under [`PREFIX`], beside the host's
//! other notes, and never reads or writes a kernel key.
//!
//! Every write that must survive a crash comes before the effect it
//! describes, so a crash leaves [`LineState::Unknown`] or a bound slot,
//! never an effect nobody recorded.

mod handover;
mod replies;
use senate_core::personal::{PersonalReply, ReplyDelivery};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use senate_core::personal::{
    BatchReceipt, DispatchCheck, DispatchIntent, DispatchReceipt, DispatchRecord, GrantBatch,
    GrantReceipt, LineState, MAX_LINES, PersonalDesk, PersonalError, PersonalPolicy, Standing,
};
use senate_core::secretary_work::SecretaryGrant;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sins::api::ThreadOperation;
use sins::committee_seat::{CommitteeSeatAction, CommitteeSeatChange};
use sins::engine::ApiFailure;
use sins::engine::host::{LocalIdentity, ops, procedure};
use sins::engine::procedure::TaskCommand;
use sins::storage::{LogError, LogStore};
use std::collections::{BTreeMap, BTreeSet};

use sins::{
    Address, ChairPayload, ChairSource, CommitteeId, Event, EventId, ExecutionAuthMode,
    ExecutionAuthPayload, SenatorName, Seq,
};
use tokio::sync::Mutex;

/// The host's own registry namespace. No kernel key starts with it.
const PREFIX: &str = "senate-personal:v1:";
const PAGE: usize = 500;

/// The mutable half of a line. Its terms are in the immutable batch.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Line {
    batch: EventId,
    /// Where the log stood when the person was shown the chair: a chair
    /// change after it ends the grant.
    since: Seq,
    line: LineState,
    /// How far this copy was already searched for one, within one call.
    #[serde(skip)]
    searched: Seq,
}

/// What an operation was bound to, once and for good.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Binding {
    operation: EventId,
    actor: SenatorName,
    item: EventId,
    grant: EventId,
    slot: u32,
    digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repeat_of: Option<EventId>,
}

/// Where a bound slot's request was found. Recording it settles the
/// operation: no chair change came before the request, and the kernel
/// itself ends a request whose chair changes later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Root {
    seq: Seq,
    event: EventId,
}

fn batch_key(id: &EventId) -> String {
    format!("{PREFIX}batch:{id}")
}
fn line_key(id: &EventId) -> String {
    format!("{PREFIX}line:{id}")
}
fn operation_key(id: &EventId) -> String {
    format!("{PREFIX}operation:{id}")
}
fn slot_prefix(grant: &EventId) -> String {
    format!("{PREFIX}slot:{grant}:")
}
fn slot_key(grant: &EventId, slot: u32) -> String {
    format!("{}{slot}", slot_prefix(grant))
}
fn root_prefix(grant: &EventId) -> String {
    format!("{PREFIX}root:{grant}:")
}

fn root_key(grant: &EventId, slot: u32) -> String {
    format!("{}{slot}", root_prefix(grant))
}

fn stored(error: LogError) -> PersonalError {
    PersonalError::Unknown(format!("the control plane's store did not answer: {error}"))
}

fn encode(value: &impl Serialize) -> Result<serde_json::Value, PersonalError> {
    serde_json::to_value(value).map_err(|e| PersonalError::Invalid(e.to_string()))
}

fn decode<T: DeserializeOwned>(value: serde_json::Value) -> Result<T, PersonalError> {
    serde_json::from_value(value)
        .map_err(|e| PersonalError::Unknown(format!("a personal receipt cannot be read: {e}")))
}

/// This call certainly had no effect. An earlier submission of the same
/// operation can still wait in the committee's writer.
fn refused(failure: &ApiFailure) -> bool {
    (400..500).contains(&failure.status())
}

/// What this process knows of dispatches, so that a permit nobody
/// dispatched personally costs no read. `None` when the records could not
/// be read: then every permit is checked against the log.
#[derive(Clone, Default)]
pub(crate) struct Known(Arc<std::sync::Mutex<Option<Operations>>>);

#[derive(Default)]
struct Operations {
    /// Bound to a slot without a recorded request, with their grant.
    unsettled: BTreeMap<EventId, SecretaryGrant>,
    /// Where any personal request can stand. Each is bound before it is sent.
    committees: BTreeSet<CommitteeId>,
}

impl Known {
    /// For a server without a desk, which can add no operation.
    pub(crate) async fn without_desk(store: &dyn LogStore) -> Self {
        let known = Self::default();
        let held = store.registry(&format!("{PREFIX}operation:")).await;
        if held.is_ok_and(|held| held.is_empty()) {
            *known.lock() = Some(Operations::default());
        }
        known
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Operations>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether a decision on `committee` can be a personal request.
    pub(crate) fn may_be_personal(&self, committee: &CommitteeId) -> bool {
        self.lock()
            .as_ref()
            .is_none_or(|known| known.committees.contains(committee))
    }
}

pub struct Personal {
    pub(crate) governance: Option<Arc<crate::Admin>>,
    replies: Arc<replies::Replies>,
    ops: ops::Context,
    identity: LocalIdentity,
    store: Arc<dyn LogStore>,
    policy: PersonalPolicy,
    reader_blocker: Option<&'static str>,
    /// Issuing, revoking and dispatching take turns: once a revocation
    /// returns, no dispatch that was under way can still submit.
    turn: Arc<Mutex<()>>,
    // Serialize the open-entry pass with a root or decision in flight.
    // Take this before turn and release both before invalidating replies.
    handovers: Arc<Mutex<()>>,
    known: Known,
}

impl Clone for Personal {
    fn clone(&self) -> Self {
        Self {
            governance: self.governance.clone(),
            ops: self.ops.clone(),
            replies: self.replies.clone(),
            identity: self.identity.clone(),
            store: self.store.clone(),
            policy: self.policy,
            reader_blocker: self.reader_blocker,
            turn: self.turn.clone(),
            handovers: self.handovers.clone(),
            known: self.known.clone(),
        }
    }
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
        policy: PersonalPolicy,
        reader_blocker: Option<&'static str>,
        observer: Arc<sins::engine::host::Observation>,
    ) -> Self {
        Self {
            governance: None,
            replies: Arc::new(replies::Replies::new(observer)),
            ops,
            identity,
            store,
            policy,
            reader_blocker,
            turn: Arc::default(),
            handovers: Arc::default(),
            known: Known::default(),
        }
    }

    /// Learn at startup what earlier runs dispatched.
    pub(crate) async fn load_known(&self) -> Known {
        let read = async {
            let mut found = Operations::default();
            for record in self.dispatched().await? {
                if record.root.is_none() {
                    let (grant, _) = self.grant(&record.grant).await?;
                    found.unsettled.insert(record.operation, grant);
                }
                found.committees.insert(record.committee);
            }
            Ok::<_, PersonalError>(found)
        };
        match read.await {
            Ok(found) => *self.known.lock() = Some(found),
            Err(error) => tracing::warn!(%error, "checking every permit against personal records"),
        }
        self.known.clone()
    }

    /// Whether the kernel's permit may be handed out. One for a personal
    /// request waits until its operation is settled. The caller must report
    /// `false` as "ask again": a missing permit cancels the delivery.
    pub(crate) async fn settled(
        &self,
        committee: &CommitteeId,
        decision: &EventId,
    ) -> Result<bool, PersonalError> {
        let now = Utc::now();
        if self.known.lock().as_ref().is_some_and(|known| {
            !known
                .unsettled
                .values()
                .any(|grant| &grant.committee == committee && grant.expires_at > now)
        }) {
            return Ok(true);
        }
        let event = self.store.get_by_id(committee, decision).await;
        let Some(event) = event.map_err(stored)? else {
            return Ok(false);
        };
        let Some(ExecutionAuthMode::PersonalSecretary { grant_id, slot, .. }) =
            ExecutionAuthPayload::of(&event).map(|auth| auth.mode)
        else {
            return Ok(true);
        };
        if self.recorded(&grant_id, slot).await?.is_some() {
            return Ok(true);
        }
        // Usually the dispatch is about to record it. Spare the caller a
        // whole recheck interval, without hanging on a stalled writer.
        let wait = std::time::Duration::from_secs(1);
        drop(tokio::time::timeout(wait, self.turn.lock()).await);
        Ok(self.recorded(&grant_id, slot).await?.is_some())
    }

    async fn recorded(&self, grant: &EventId, slot: u32) -> Result<Option<Root>, PersonalError> {
        self.store
            .registry_value(&root_key(grant, slot))
            .await
            .map_err(stored)?
            .map(decode)
            .transpose()
    }

    fn person(&self) -> Result<ops::Person, PersonalError> {
        self.identity
            .identify(&self.ops)
            .map_err(|e| PersonalError::Refused(e.message().to_owned()))
    }

    fn check_batch(&self, batch: &GrantBatch) -> Result<(), PersonalError> {
        let invalid = |message: &str| Err(PersonalError::Invalid(message.to_owned()));
        if batch.lines.is_empty() || batch.lines.len() > MAX_LINES {
            return invalid("a confirmation covers 1 to 20 grants");
        }
        if batch.sources.iter().enumerate().any(|(i, s)| {
            s.trim().is_empty() || s.chars().any(char::is_control) || batch.sources[..i].contains(s)
        }) {
            return invalid("Invalid or duplicate machine / 机器无效或重复");
        }
        let owner = self.person()?.into_name();
        let now = Utc::now();
        let longest = now + TimeDelta::days(self.policy.max_days.into());
        let (mut ids, mut scopes) = (BTreeSet::new(), BTreeSet::new());
        for line in &batch.lines {
            if line.principal != owner {
                return invalid("every grant is the confirming person's own");
            }
            if line.expires_at <= now || line.expires_at > longest {
                return invalid("a grant's end lies outside the allowed term");
            }
            if line.max_requests == 0 || line.max_requests > self.policy.max_requests {
                return invalid("a grant's request count lies outside the allowed range");
            }
            if line.max_children > self.policy.max_children {
                return invalid("a grant's child count is above the allowed limit");
            }
            if !ids.insert(line.id.clone()) {
                return invalid("two grants share one id");
            }
            // Overlapping grants add up, which one table would not show.
            if !scopes.insert((
                line.secretary.clone(),
                line.committee.clone(),
                line.chair.clone(),
            )) {
                return invalid("two grants cover the same secretary, committee and chair");
            }
        }
        Ok(())
    }

    async fn batch(&self, id: &EventId) -> Result<Option<GrantBatch>, PersonalError> {
        self.store
            .registry_value(&batch_key(id))
            .await
            .map_err(stored)?
            .map(decode)
            .transpose()
    }

    async fn line(&self, id: &EventId) -> Result<Option<Line>, PersonalError> {
        self.store
            .registry_value(&line_key(id))
            .await
            .map_err(stored)?
            .map(decode)
            .transpose()
    }

    async fn put_line(&self, id: &EventId, line: &Line) -> Result<(), PersonalError> {
        self.store
            .put_registry(&line_key(id), Some(encode(line)?))
            .await
            .map_err(stored)
    }

    /// A grant's confirmed terms and its line.
    async fn grant(&self, id: &EventId) -> Result<(SecretaryGrant, Line), PersonalError> {
        let unknown = || PersonalError::Refused("no such personal grant".into());
        let line = self.line(id).await?.ok_or_else(unknown)?;
        let grant = self
            .batch(&line.batch)
            .await?
            .and_then(|batch| batch.lines.into_iter().find(|g| &g.id == id))
            .ok_or_else(unknown)?;
        Ok((grant, line))
    }

    /// Whether another senator took, or this one left, the chair since the
    /// person was shown it. The kernel only compares names, so a chair who leaves and
    /// returns would find the old grant's unused slots open again.
    async fn chair_changed(
        &self,
        grant: &SecretaryGrant,
        line: &mut Line,
    ) -> Result<bool, PersonalError> {
        let mut after = line.since.max(line.searched);
        loop {
            let page = self
                .store
                .read(&grant.committee, after, PAGE)
                .await
                .map_err(stored)?;
            let Some(last) = page.last() else {
                line.searched = after;
                return Ok(false);
            };
            after = last.seq;
            if page.iter().any(|event| {
                ChairPayload::of(event).is_some_and(|set| set.senator != grant.chair)
                    || CommitteeSeatChange::of(event).is_some_and(|seat| {
                        seat.senator == grant.chair && seat.action == CommitteeSeatAction::Unseat
                    })
            }) {
                return Ok(true);
            }
        }
    }

    /// The request in the log that spent `slot`, whoever recorded it.
    async fn find_root(
        &self,
        grant: &SecretaryGrant,
        slot: u32,
        since: Seq,
    ) -> Result<Option<Event>, PersonalError> {
        let mut after = since;
        loop {
            let page = self
                .store
                .read(&grant.committee, after, PAGE)
                .await
                .map_err(stored)?;
            let Some(last) = page.last() else {
                return Ok(None);
            };
            after = last.seq;
            let found = page.into_iter().find(|event| {
                event.thread.is_none()
                    && ExecutionAuthPayload::of(event).is_some_and(|auth| {
                        matches!(auth.mode, ExecutionAuthMode::PersonalSecretary {
                            ref grant_id, slot: spent, ..
                        } if grant_id == &grant.id && spent == slot)
                    })
            });
            if found.is_some() {
                return Ok(found);
            }
        }
    }

    async fn roots(&self, grant: &EventId) -> Result<Vec<Root>, PersonalError> {
        self.store
            .registry(&root_prefix(grant))
            .await
            .map_err(stored)?
            .into_iter()
            .map(|(_, value)| decode(value))
            .collect()
    }

    async fn receipt(
        &self,
        grant: SecretaryGrant,
        mut line: Line,
    ) -> Result<GrantReceipt, PersonalError> {
        let bound = self
            .store
            .registry(&slot_prefix(&grant.id))
            .await
            .map_err(stored)?
            .len();
        let mut root_events: Vec<_> = self
            .roots(&grant.id)
            .await?
            .into_iter()
            .map(|r| r.event)
            .collect();
        root_events.sort();
        let standing = match line.line {
            LineState::Issued if grant.expires_at <= Utc::now() => Standing::Expired,
            LineState::Issued => {
                if self.chair_changed(&grant, &mut line).await? {
                    Standing::ChairChanged
                } else {
                    Standing::Unverified
                }
            }
            // Not confirmed: the kernel may still allow what was already sent.
            LineState::Revoking => Standing::Unverified,
            LineState::Revoked { .. } => Standing::Revoked,
            LineState::NotTried | LineState::Unknown | LineState::Refused { .. } => {
                Standing::NotIssued
            }
        };
        Ok(GrantReceipt {
            sources: self
                .batch(&line.batch)
                .await?
                .ok_or_else(|| PersonalError::Unknown("Missing grant batch".into()))?
                .sources,
            batch: line.batch,
            grant,
            line: line.line,
            standing,
            bound: u32::try_from(bound).unwrap_or(u32::MAX),
            submitted: u32::try_from(root_events.len()).unwrap_or(u32::MAX),
            root_events,
        })
    }

    async fn batch_receipt(&self, batch: &GrantBatch) -> Result<BatchReceipt, PersonalError> {
        let mut lines = Vec::with_capacity(batch.lines.len());
        for grant in &batch.lines {
            let line = self.line(&grant.id).await?.unwrap_or(Line {
                batch: batch.id.clone(),
                since: Seq::ZERO,
                line: LineState::NotTried,
                searched: Seq::ZERO,
            });
            lines.push(self.receipt(grant.clone(), line).await?);
        }
        Ok(BatchReceipt {
            id: batch.id.clone(),
            confirmed_at: batch.confirmed_at,
            lines,
        })
    }

    /// Why the chair the person was shown cannot be granted work now. Only an
    /// explicit appointment leaves an event for every way it can end.
    async fn unsuitable_chair(
        &self,
        grant: &SecretaryGrant,
        line: &mut Line,
    ) -> Result<Option<String>, PersonalError> {
        let committee = Ok(grant.committee.to_string());
        let info = ops::roles::get_chair(self.ops.clone(), self.person()?, None, committee)
            .await
            .map_err(|e| PersonalError::Unknown(e.message().to_owned()))?;
        if info.chair.as_ref() != Some(&grant.chair) || info.source != Some(ChairSource::Set) {
            return Ok(Some(
                "the committee needs this chair, explicitly appointed".into(),
            ));
        }
        let changed = self.chair_changed(grant, line).await?;
        Ok(changed.then(|| "the committee's chair changed since the confirmation".into()))
    }

    /// Issue one line. `false` stops the rest of the batch.
    async fn issue_line(
        &self,
        batch: &GrantBatch,
        grant: &SecretaryGrant,
    ) -> Result<bool, PersonalError> {
        let mut line = match self.line(&grant.id).await? {
            Some(line) if line.batch != batch.id => {
                return Err(PersonalError::Conflict(
                    "a grant id belongs to another confirmation".into(),
                ));
            }
            Some(line) => match line.line {
                LineState::Issued => return Ok(true),
                // Settled: a new grant needs a new id and a new confirmation.
                LineState::Refused { .. } | LineState::Revoking | LineState::Revoked { .. } => {
                    return Ok(false);
                }
                LineState::NotTried | LineState::Unknown => line,
            },
            None => {
                let since = *batch.seen.get(&grant.committee).ok_or_else(|| {
                    PersonalError::Invalid("the confirmation names no log position".into())
                })?;
                let mut line = Line {
                    batch: batch.id.clone(),
                    since,
                    line: LineState::Unknown,
                    searched: Seq::ZERO,
                };
                if let Some(reason) = self.unsuitable_chair(grant, &mut line).await? {
                    line.line = LineState::Refused { reason };
                    self.put_line(&grant.id, &line).await?;
                    return Ok(false);
                }
                line
            }
        };
        line.line = LineState::Unknown;
        self.put_line(&grant.id, &line).await?;
        let person = self.person()?;
        match ops::secretary_work::issue_grant(&self.ops, &person, grant.clone()).await {
            Ok(()) => line.line = LineState::Issued,
            Err(failure) if refused(&failure) => {
                line.line = LineState::Refused {
                    reason: failure.message().to_owned(),
                };
            }
            // It may hold. The same ids settle it on the next attempt.
            Err(_) => return Ok(false),
        }
        self.put_line(&grant.id, &line).await?;
        Ok(line.line == LineState::Issued)
    }

    async fn issue_now(self, batch: GrantBatch) -> Result<BatchReceipt, PersonalError> {
        let _turn = self.turn.lock().await;
        // A stopped engine refuses here, before anything is recorded.
        self.person()?;
        match self.batch(&batch.id).await? {
            Some(before) if before != batch => {
                return Err(PersonalError::Conflict(
                    "this confirmation was recorded with other terms".into(),
                ));
            }
            Some(_) => {
                // What is still to be attempted must fit today's limits.
                for grant in &batch.lines {
                    let line = self.line(&grant.id).await?.map(|line| line.line);
                    if matches!(line, None | Some(LineState::NotTried | LineState::Unknown)) {
                        self.check_batch(&batch)?;
                        break;
                    }
                }
            }
            None => {
                self.check_batch(&batch)?;
                if !self
                    .store
                    .bind_registry(&[(batch_key(&batch.id), encode(&batch)?)])
                    .await
                    .map_err(stored)?
                {
                    return Err(PersonalError::Conflict(
                        "this confirmation was recorded with other terms".into(),
                    ));
                }
            }
        }
        for grant in &batch.lines {
            if !self.issue_line(&batch, grant).await? {
                break;
            }
        }
        self.batch_receipt(&batch).await
    }

    /// End a grant in the kernel, then end what each of its requests can
    /// still hand on. The second step writes to the log, which is how a
    /// machine that checked a permit a moment ago learns not to start.
    async fn end(&self, grant: &SecretaryGrant, line: &mut Line) -> Result<(), PersonalError> {
        if !matches!(line.line, LineState::Revoked { .. }) {
            line.line = LineState::Revoking;
            self.put_line(&grant.id, line).await?;
        }
        let person = self.person()?;
        if let Err(failure) = ops::secretary_work::revoke_grant(&self.ops, &person, &grant.id).await
            && !refused(&failure)
        {
            return Err(PersonalError::Unknown(format!(
                "the revocation is not confirmed, repeat it: {}",
                failure.message()
            )));
        }
        // A refusal means the kernel never knew the id. This record alone
        // keeps a later attempt from issuing it.
        for root in self.submitted(grant, line).await? {
            self.end_root(grant, &root).await?;
        }
        if !matches!(line.line, LineState::Revoked { .. }) {
            line.line = LineState::Revoked { at: Utc::now() };
            self.put_line(&grant.id, line).await?;
        }
        // The kernel permits nothing under this grant any more.
        if let Some(known) = self.known.lock().as_mut() {
            known.unsettled.retain(|_, held| held.id != grant.id);
        }
        Ok(())
    }

    /// Every request spent under the grant, including one whose reply was
    /// lost before it was recorded.
    async fn submitted(
        &self,
        grant: &SecretaryGrant,
        line: &Line,
    ) -> Result<Vec<Root>, PersonalError> {
        let known = self.roots(&grant.id).await?;
        let bound = self
            .store
            .registry(&slot_prefix(&grant.id))
            .await
            .map_err(stored)?;
        if bound.len() == known.len() {
            return Ok(known);
        }
        let mut all = Vec::with_capacity(bound.len());
        for (_, operation) in bound {
            let operation: EventId = decode(operation)?;
            if let Some(binding) = self.binding(&operation).await?
                && let Some(root) = self.find_root(grant, binding.slot, line.since).await?
            {
                all.push(self.record_root(&binding, &root).await?);
            }
        }
        Ok(all)
    }

    async fn end_root(&self, grant: &SecretaryGrant, root: &Root) -> Result<(), PersonalError> {
        let person = self.person()?;
        let command = TaskCommand {
            // One id per request: repeating a revocation writes nothing new.
            id: EventId::derived(
                root.event.timestamp_ms(),
                &format!("{PREFIX}end:{}", root.event),
            ),
            committee: grant.committee.clone(),
            from: Address::from(
                SenatorName::new(grant.principal.clone())
                    .map_err(|e| PersonalError::Invalid(e.to_string()))?,
            ),
            root: root.seq,
            operation: ThreadOperation::RevokeDelegation,
        };
        match procedure::invoke(&self.ops, &person, None, command).await {
            Ok(_) => Ok(()),
            // Nothing was handed on, or it ended already.
            Err(failure) if refused(&failure) => {
                tracing::debug!(root = %root.seq, reason = failure.message(), "nothing to end");
                Ok(())
            }
            Err(failure) => Err(PersonalError::Unknown(format!(
                "a request's delegation is not confirmed ended, repeat the revocation: {}",
                failure.message()
            ))),
        }
    }

    async fn revoke_now(self, id: EventId) -> Result<GrantReceipt, PersonalError> {
        let _turn = self.turn.lock().await;
        // A stopped engine refuses here, before anything is recorded.
        self.person()?;
        let (grant, mut line) = self.grant(&id).await?;
        self.end(&grant, &mut line).await?;
        self.receipt(grant, line).await
    }

    async fn binding(&self, operation: &EventId) -> Result<Option<Binding>, PersonalError> {
        self.store
            .registry_value(&operation_key(operation))
            .await
            .map_err(stored)?
            .map(decode)
            .transpose()
    }

    /// Send the same item and text to a committee again only when the caller
    /// names the latest time it was sent, under any grant, and only once that
    /// attempt is settled. Checked in the same turn as the send: after a lost
    /// reply even the caller may no longer know which operation it used.
    async fn refuse_duplicate(
        &self,
        grant: &SecretaryGrant,
        wanted: &Binding,
    ) -> Result<(), PersonalError> {
        let mut sent = Vec::new();
        let operations = format!("{PREFIX}operation:");
        for (_, value) in self.store.registry(&operations).await.map_err(stored)? {
            let earlier: Binding = decode(value)?;
            if earlier.item != wanted.item || earlier.digest != wanted.digest {
                continue;
            }
            let (held, mut line) = self.grant(&earlier.grant).await?;
            if held.committee != grant.committee {
                continue;
            }
            if self.recorded(&held.id, earlier.slot).await?.is_none() {
                // Only a confirmed revocation waits for a submission still in
                // the committee's writer. After it, the log has the answer.
                if line.line == LineState::Revoking || held.expires_at <= Utc::now() {
                    Box::pin(self.end(&held, &mut line)).await?;
                }
                if matches!(line.line, LineState::Revoked { .. })
                    && self
                        .find_root(&held, earlier.slot, line.since)
                        .await?
                        .is_none()
                {
                    continue;
                }
                return Err(PersonalError::Conflict(format!(
                    "unsettled dispatch: {} must repeat operation {} with the identical item, grant and text, or the person must revoke grant {}",
                    earlier.actor, earlier.operation, held.id
                )));
            }
            sent.push(earlier);
        }
        let latest = sent
            .iter()
            .map(|b| &b.operation)
            .find(|id| !sent.iter().any(|b| b.repeat_of.as_ref() == Some(*id)));
        if wanted.repeat_of.as_ref() == latest {
            return Ok(());
        }
        Err(PersonalError::Conflict(match latest {
            Some(id) => {
                format!("this work was already sent, to send it again set repeat_of to {id}")
            }
            None => "repeat_of names no settled operation for this item and text".into(),
        }))
    }

    /// Choose a free slot without reserving it until the host check passes.
    async fn free_slot(&self, grant: &SecretaryGrant) -> Result<u32, PersonalError> {
        let prefix = slot_prefix(&grant.id);
        let mut taken = BTreeSet::new();
        for (key, _) in self.store.registry(&prefix).await.map_err(stored)? {
            let slot: u32 = key
                .strip_prefix(&prefix)
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| PersonalError::Unknown("invalid personal slot".into()))?;
            taken.insert(slot);
        }
        (0..grant.max_requests)
            .find(|slot| !taken.contains(slot))
            .ok_or_else(|| PersonalError::Refused("the grant's requests are used up".into()))
    }

    async fn bind(&self, wanted: &Binding) -> Result<(), PersonalError> {
        let entries = [
            (operation_key(&wanted.operation), encode(wanted)?),
            (
                slot_key(&wanted.grant, wanted.slot),
                encode(&wanted.operation)?,
            ),
        ];
        if self.store.bind_registry(&entries).await.map_err(stored)? {
            Ok(())
        } else {
            Err(PersonalError::Conflict(
                "another operation took the slot, repeat the same one".into(),
            ))
        }
    }

    async fn record_root(&self, binding: &Binding, event: &Event) -> Result<Root, PersonalError> {
        let root = Root {
            seq: event.seq,
            event: event.id.clone(),
        };
        if self
            .store
            .bind_registry(&[(root_key(&binding.grant, binding.slot), encode(&root)?)])
            .await
            .map_err(stored)?
        {
            Ok(root)
        } else {
            Err(PersonalError::Unknown(
                "two requests claim one slot, ask the person".into(),
            ))
        }
    }

    async fn dispatch_now(
        self,
        actor: SenatorName,
        intent: DispatchIntent,
        check: Arc<dyn DispatchCheck>,
    ) -> Result<DispatchReceipt, PersonalError> {
        if intent.body.trim().is_empty() {
            return Err(PersonalError::Invalid("the request is empty".into()));
        }
        let _turn = self.turn.lock().await;
        // A stopped engine refuses here, before anything is recorded.
        self.person()?;
        let (grant, mut line) = self.grant(&intent.grant).await?;
        // The same words for every reason a stranger could probe.
        if grant.secretary != actor {
            return Err(PersonalError::Refused("no such personal grant".into()));
        }
        let before = self.binding(&intent.operation).await?;
        let mut binding = Binding {
            operation: intent.operation.clone(),
            actor: actor.clone(),
            item: intent.item.clone(),
            grant: intent.grant.clone(),
            slot: 0,
            digest: intent.digest(),
            repeat_of: intent.repeat_of.clone(),
        };
        if let Some(before) = &before {
            // Settle a repeated operation from the log first: its request
            // may stand even though the grant has ended since.
            binding.slot = before.slot;
            if binding.repeat_of.is_none() {
                binding.repeat_of.clone_from(&before.repeat_of);
            }
            if &binding != before {
                return Err(PersonalError::Conflict(
                    "this operation was sent before with other content".into(),
                ));
            }
            if let Some(event) = self.find_root(&grant, binding.slot, line.since).await? {
                return self.settle(&grant, &mut line, &binding, &event, true).await;
            }
        }
        self.check_handover_dispatch(&intent.item, &actor, &line.batch)
            .await?;
        let over = if line.line != LineState::Issued {
            Some("the grant is not in force")
        } else if grant.expires_at <= Utc::now() {
            Some("the grant has expired")
        } else {
            self.ended_by_chair(&grant, &mut line).await?
        };
        if let Some(reason) = over {
            return self
                .refuse(&grant, &mut line, &binding, before.is_some(), reason)
                .await;
        }
        // Declining this attempt cannot recall an earlier one.
        let declined = |reason: String| {
            if before.is_some() {
                PersonalError::Unknown(format!(
                    "an earlier attempt may still reach the log, repeat the same operation: {reason}"
                ))
            } else {
                PersonalError::Refused(reason)
            }
        };
        if before.is_none() {
            self.refuse_duplicate(&grant, &binding).await?;
            binding.slot = self.free_slot(&grant).await?;
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), check.before_send(&grant))
            .await
            .map_err(|_| declined("personal dispatch checks timed out".into()))?
            .map_err(|e| declined(e.to_string()))?;
        if grant.expires_at <= Utc::now() {
            return Err(declined("the grant has expired".into()));
        }
        // Hold its permit back before the request can exist.
        if let Some(known) = self.known.lock().as_mut() {
            let operation = binding.operation.clone();
            known.unsettled.insert(operation, grant.clone());
            known.committees.insert(grant.committee.clone());
        }
        if before.is_none() {
            self.bind(&binding).await?;
        }
        // The chair may have changed and changed back during the check.
        if let Some(reason) = self.ended_by_chair(&grant, &mut line).await? {
            return self
                .refuse(&grant, &mut line, &binding, before.is_some(), reason)
                .await;
        }
        let person = self.person().map_err(|e| declined(e.to_string()))?;
        let sent = ops::secretary_work::dispatch(
            &self.ops,
            &person,
            &actor,
            &grant.id,
            binding.slot,
            intent.body,
        )
        .await;
        let (event, replayed) = match sent {
            Ok(event) => (event, before.is_some()),
            // The earlier attempt may have been written while this one was
            // refused, for example by a dismissal in between.
            Err(failure) if refused(&failure) => {
                match self.find_root(&grant, binding.slot, line.since).await? {
                    Some(event) => (event, true),
                    None => return Err(declined(failure.message().to_owned())),
                }
            }
            Err(failure) => {
                return Err(PersonalError::Unknown(format!(
                    "the request may be in the log, repeat the same operation: {}",
                    failure.message()
                )));
            }
        };
        self.settle(&grant, &mut line, &binding, &event, replayed)
            .await
    }

    /// End a grant whose chair changed since the person was shown it.
    async fn ended_by_chair(
        &self,
        grant: &SecretaryGrant,
        line: &mut Line,
    ) -> Result<Option<&'static str>, PersonalError> {
        if !self.chair_changed(grant, line).await? {
            return Ok(None);
        }
        Box::pin(self.end(grant, line)).await?;
        Ok(Some("the committee's chair changed, so the grant ended"))
    }

    /// Refuse under a grant that is over. If an earlier attempt was made, end
    /// the grant first: that waits for the writer, so the log then says for
    /// certain whether a request stands.
    async fn refuse(
        &self,
        grant: &SecretaryGrant,
        line: &mut Line,
        binding: &Binding,
        attempted: bool,
        reason: &str,
    ) -> Result<DispatchReceipt, PersonalError> {
        if attempted {
            Box::pin(self.end(grant, line)).await?;
            if let Some(event) = self.find_root(grant, binding.slot, line.since).await? {
                return self.settle(grant, line, binding, &event, true).await;
            }
        }
        Err(PersonalError::Refused(reason.to_owned()))
    }

    /// Record a request found in the log, which releases its permit. A chair
    /// change before it, or a grant already over, ends the grant first.
    async fn settle(
        &self,
        grant: &SecretaryGrant,
        line: &mut Line,
        binding: &Binding,
        event: &Event,
        replayed: bool,
    ) -> Result<DispatchReceipt, PersonalError> {
        let settled = self.recorded(&grant.id, binding.slot).await?.is_some();
        let ended = line.line != LineState::Issued
            || grant.expires_at <= Utc::now()
            || self.chair_changed(grant, line).await?;
        if ended && !settled {
            Box::pin(self.end(grant, line)).await?;
        }
        let root = self.record_root(binding, event).await?;
        if let Some(known) = self.known.lock().as_mut() {
            known.unsettled.remove(&binding.operation);
        }
        Ok(DispatchReceipt {
            operation: binding.operation.clone(),
            grant: grant.id.clone(),
            slot: binding.slot,
            committee: grant.committee.clone(),
            root: root.seq,
            event: root.event,
            replayed,
            ended,
        })
    }
}

/// Run to the end even if the caller goes away: a dropped connection must
/// not leave a step half recorded.
async fn finish<T: Send + 'static>(
    work: impl Future<Output = Result<T, PersonalError>> + Send + 'static,
) -> Result<T, PersonalError> {
    tokio::spawn(work)
        .await
        .map_err(|_| PersonalError::Unknown("the control plane stopped midway".into()))?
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

    async fn unavailable(&self, actor: &SenatorName, intent: &DispatchIntent) {
        if let Err(error) = self
            .dispatch_status(
                actor,
                intent,
                &Err(PersonalError::Refused("cannot read team item".into())),
            )
            .await
        {
            tracing::warn!(%error,"handover status unconfirmed");
        }
    }
    async fn review(
        &self,
        actor: &SenatorName,
        review: senate_core::handover::Review,
        check: Arc<dyn DispatchCheck>,
    ) -> Result<senate_core::handover::ReviewReceipt, PersonalError> {
        finish(self.clone().review_now(actor.clone(), review, check)).await
    }
    async fn handover(
        &self,
        source: senate_core::handover::HandoverSource,
        goal: senate_core::handover::Goal,
    ) -> Result<senate_core::handover::HandoverReceipt, PersonalError> {
        let desk = self.clone();
        finish(async move {
            let result = desk.send_goal(source, goal).await;
            // Even an uncertain append may have reached the writer.
            desk.replies.invalidate().await;
            result
        })
        .await
    }
    async fn handover_result(
        &self,
        source: senate_core::handover::HandoverSource,
        key: String,
    ) -> Result<senate_core::handover::HandoverResult, PersonalError> {
        self.result_for(source, key).await
    }
    async fn intake(&self) -> Result<Vec<senate_core::handover::Intake>, PersonalError> {
        self.intake_view().await
    }
    async fn position(&self, committee: &CommitteeId) -> Result<Seq, PersonalError> {
        self.store.head(committee).await.map_err(stored)
    }

    fn reader_blocker(&self) -> Option<&'static str> {
        self.reader_blocker
    }

    async fn issue(&self, batch: GrantBatch) -> Result<BatchReceipt, PersonalError> {
        if !self.policy.enabled {
            return Err(PersonalError::Disabled);
        }
        finish(self.clone().issue_now(batch)).await
    }

    async fn receipts(&self) -> Result<Vec<GrantReceipt>, PersonalError> {
        let mut all = Vec::new();
        for (_, value) in self
            .store
            .registry(&format!("{PREFIX}batch:"))
            .await
            .map_err(stored)?
        {
            all.extend(self.batch_receipt(&decode(value)?).await?.lines);
        }
        Ok(all)
    }

    async fn confirmed(&self, batch: &EventId) -> Result<Option<GrantBatch>, PersonalError> {
        self.batch(batch).await
    }

    // Seeing and ending grants works while new ones are turned off.
    async fn revoke(&self, grant: &EventId) -> Result<GrantReceipt, PersonalError> {
        finish(self.clone().revoke_now(grant.clone())).await
    }

    async fn dispatched(&self) -> Result<Vec<DispatchRecord>, PersonalError> {
        let mut all = Vec::new();
        for (_, value) in self
            .store
            .registry(&format!("{PREFIX}operation:"))
            .await
            .map_err(stored)?
        {
            let binding: Binding = decode(value)?;
            let (grant, _) = self.grant(&binding.grant).await?;
            let root = self.recorded(&binding.grant, binding.slot).await?;
            all.push(DispatchRecord {
                actor: binding.actor,
                digest: binding.digest,
                repeat_of: binding.repeat_of,
                item: binding.item,
                operation: binding.operation,
                grant: binding.grant,
                slot: binding.slot,
                committee: grant.committee,
                root: root.map(|root| root.seq),
            });
        }
        Ok(all)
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

    async fn dispatch(
        &self,
        actor: &SenatorName,
        intent: DispatchIntent,
        check: Arc<dyn DispatchCheck>,
    ) -> Result<DispatchReceipt, PersonalError> {
        if !self.policy.enabled {
            return Err(PersonalError::Disabled);
        }
        let desk = self.clone();
        let actor = actor.clone();
        finish(async move {
            let result = desk.clone().dispatch_now(actor.clone(), intent.clone(), check).await;
            // Even an unknown outcome may have appended a root.
            desk.replies.invalidate().await;
            if let Err(e) = desk.dispatch_status(&actor, &intent, &result).await
                && result.is_ok()
            {
                return Err(PersonalError::Unknown(format!(
                    "Dispatch recorded. Source status unknown, retry this operation only / 派单已记录，请用原操作补发状态: {e}"
                )));
            }
            result
        })
        .await
    }
}
