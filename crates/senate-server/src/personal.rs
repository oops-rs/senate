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

/// Where a bound slot's request was found.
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

/// A kernel answer that is certainly a refusal. Anything else may have
/// taken effect.
fn refused(failure: &ApiFailure) -> bool {
    (400..500).contains(&failure.status())
}

pub struct Personal {
    replies: Arc<replies::Replies>,
    ops: ops::Context,
    identity: LocalIdentity,
    store: Arc<dyn LogStore>,
    policy: PersonalPolicy,
    reader_blocker: Option<&'static str>,
    /// Issuing, revoking and dispatching take turns: once a revocation
    /// returns, no dispatch that was under way can still submit.
    turn: Arc<Mutex<()>>,
}

impl Clone for Personal {
    fn clone(&self) -> Self {
        Self {
            ops: self.ops.clone(),
            replies: self.replies.clone(),
            identity: self.identity.clone(),
            store: self.store.clone(),
            policy: self.policy,
            reader_blocker: self.reader_blocker,
            turn: self.turn.clone(),
        }
    }
}

impl Personal {
    pub(crate) fn new(
        ops: ops::Context,
        identity: LocalIdentity,
        store: Arc<dyn LogStore>,
        policy: PersonalPolicy,
        reader_blocker: Option<&'static str>,
        observer: Arc<sins::engine::host::Observation>,
    ) -> Self {
        Self {
            replies: Arc::new(replies::Replies::new(observer)),
            ops,
            identity,
            store,
            policy,
            reader_blocker,
            turn: Arc::default(),
        }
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
        let owner = self.person()?.into_name();
        let now = Utc::now();
        let longest = now + TimeDelta::days(self.policy.max_days.into());
        let (mut ids, mut scopes) = (
            std::collections::BTreeSet::new(),
            std::collections::BTreeSet::new(),
        );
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

    /// Whether another senator took, or this one left, the chair after
    /// `since`. The kernel only compares names, so a chair who leaves and
    /// returns would find the old grant's unused slots open again.
    async fn chair_changed(
        &self,
        committee: &CommitteeId,
        chair: &SenatorName,
        since: Seq,
    ) -> Result<bool, PersonalError> {
        let mut after = since;
        loop {
            let page = self
                .store
                .read(committee, after, PAGE)
                .await
                .map_err(stored)?;
            let Some(last) = page.last() else {
                return Ok(false);
            };
            after = last.seq;
            if page.iter().any(|event| {
                ChairPayload::of(event).is_some_and(|set| &set.senator != chair)
                    || CommitteeSeatChange::of(event).is_some_and(|seat| {
                        &seat.senator == chair && seat.action == CommitteeSeatAction::Unseat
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
        line: Line,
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
                if self
                    .chair_changed(&grant.committee, &grant.chair, line.since)
                    .await?
                {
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
        since: Seq,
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
        let changed = self
            .chair_changed(&grant.committee, &grant.chair, since)
            .await?;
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
                };
                if let Some(reason) = self.unsuitable_chair(grant, since).await? {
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
            let (held, line) = self.grant(&earlier.grant).await?;
            if held.committee != grant.committee {
                continue;
            }
            let root = format!("{}{}", root_prefix(&held.id), earlier.slot);
            let settled = self.store.registry_value(&root).await.map_err(stored)?;
            if settled.is_none() {
                // An ended grant cannot send any more, so the log has the answer.
                let ended = line.line != LineState::Issued || held.expires_at <= Utc::now();
                let found = self.find_root(&held, earlier.slot, line.since);
                if ended && found.await?.is_none() {
                    continue;
                }
                return Err(PersonalError::Conflict(format!(
                    "unsettled dispatch: {} must repeat operation {} with the identical item, grant and text",
                    earlier.actor, earlier.operation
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
        let mut taken = std::collections::BTreeSet::new();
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
        let key = format!("{}{}", root_prefix(&binding.grant), binding.slot);
        if self
            .store
            .bind_registry(&[(key, encode(&root)?)])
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
                let root = self.record_root(&binding, &event).await?;
                return Ok(receipt(&grant, &binding, root, true));
            }
        }
        if line.line != LineState::Issued {
            return Err(PersonalError::Refused("the grant is not in force".into()));
        }
        if grant.expires_at <= Utc::now() {
            return Err(PersonalError::Refused("the grant has expired".into()));
        }
        if self
            .chair_changed(&grant.committee, &grant.chair, line.since)
            .await?
        {
            self.end(&grant, &mut line).await?;
            return Err(PersonalError::Refused(
                "the committee's chair changed, so the grant ended".into(),
            ));
        }
        if before.is_none() {
            self.refuse_duplicate(&grant, &binding).await?;
            binding.slot = self.free_slot(&grant).await?;
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), check.before_send(&grant))
            .await
            .map_err(|_| PersonalError::Refused("personal dispatch checks timed out".into()))?
            .map_err(|e| PersonalError::Refused(e.to_string()))?;
        if grant.expires_at <= Utc::now() {
            return Err(PersonalError::Refused("the grant has expired".into()));
        }
        if before.is_none() {
            self.bind(&binding).await?;
        }
        let person = self.person()?;
        let event = ops::secretary_work::dispatch(
            &self.ops,
            &person,
            &actor,
            &grant.id,
            binding.slot,
            intent.body,
        )
        .await
        .map_err(|failure| {
            if refused(&failure) {
                PersonalError::Refused(failure.message().to_owned())
            } else {
                PersonalError::Unknown(format!(
                    "the request may be in the log, repeat the same operation: {}",
                    failure.message()
                ))
            }
        })?;
        let root = self.record_root(&binding, &event).await?;
        // The chair may have changed and changed back since the check above.
        if self
            .chair_changed(&grant.committee, &grant.chair, line.since)
            .await?
        {
            self.end(&grant, &mut line).await?;
            return Err(PersonalError::Refused(
                "the committee's chair changed, so the grant and this request ended".into(),
            ));
        }
        Ok(receipt(&grant, &binding, root, before.is_some()))
    }
}

fn receipt(
    grant: &SecretaryGrant,
    binding: &Binding,
    root: Root,
    replayed: bool,
) -> DispatchReceipt {
    DispatchReceipt {
        operation: binding.operation.clone(),
        grant: grant.id.clone(),
        slot: binding.slot,
        committee: grant.committee.clone(),
        root: root.seq,
        event: root.event,
        replayed,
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
            let key = format!("{}{}", root_prefix(&binding.grant), binding.slot);
            let root = self
                .store
                .registry_value(&key)
                .await
                .map_err(stored)?
                .map(decode::<Root>)
                .transpose()?;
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
            let result = desk.clone().dispatch_now(actor, intent, check).await;
            // Even an unknown outcome may have appended a root.
            desk.replies.invalidate().await;
            result
        })
        .await
    }
}
