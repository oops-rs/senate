//! The local desk reads and revokes personal grants issued before upgrade.
//! Registry entries also link old operations to their requests for delivery
//! checks and private replies. Only the kernel decides whether a permit holds.

mod handover;
mod replies;
use senate_core::personal::{PersonalReply, ReplyDelivery};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use senate_core::personal::{GrantReceipt, LineState, PersonalDesk, PersonalError, Standing};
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
    Address, ChairPayload, CommitteeId, Event, EventId, ExecutionAuthMode, ExecutionAuthPayload,
    SenatorName, Seq,
};
use tokio::sync::Mutex;

/// The host's own registry namespace. No kernel key starts with it.
const PREFIX: &str = "senate-personal:v1:";
const PAGE: usize = 500;

/// Read only the fields needed to list or revoke pre-upgrade grants.
#[derive(Deserialize)]
struct LegacyBatch {
    id: EventId,
    lines: Vec<SecretaryGrant>,
}

struct DispatchRecord {
    actor: SenatorName,
    item: EventId,
    operation: EventId,
    grant: EventId,
    slot: u32,
    committee: CommitteeId,
    root: Option<Seq>,
}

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

    async fn batch(&self, id: &EventId) -> Result<Option<LegacyBatch>, PersonalError> {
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
            grant,
            line: line.line,
            standing,
            root_events,
        })
    }

    async fn batch_receipt(&self, batch: &LegacyBatch) -> Result<Vec<GrantReceipt>, PersonalError> {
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
        Ok(lines)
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

    async fn receipts(&self) -> Result<Vec<GrantReceipt>, PersonalError> {
        let mut all = Vec::new();
        for (_, value) in self
            .store
            .registry(&format!("{PREFIX}batch:"))
            .await
            .map_err(stored)?
        {
            all.extend(self.batch_receipt(&decode(value)?).await?);
        }
        Ok(all)
    }

    // Seeing and ending grants works while new ones are turned off.
    async fn revoke(&self, grant: &EventId) -> Result<GrantReceipt, PersonalError> {
        finish(self.clone().revoke_now(grant.clone())).await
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

impl Personal {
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
}
