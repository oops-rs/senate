//! News of the requests that a secretary sent under a personal grant, for
//! that secretary only. Subscribe before replay. Notifications (including
//! lag) are hints only. Log order decides.
use super::*;
use senate_core::personal::ReplyChange;
use senate_core::secretary_work::{SecretaryReminder, SecretaryWorkOp, SecretaryWorkRequest};
use sins::{
    ExecutionAuthMode, ExecutionAuthPayload, Kind, Name, StatusPayload, StatusState,
    engine::host::Observation,
};
use std::collections::{BTreeMap, BTreeSet};
use tokio::sync::{OwnedMutexGuard, broadcast};

const PAGE: usize = 500;

/// One request that a secretary sent, bound to a slot of its grant.
#[derive(Deserialize)]
struct Operation {
    operation: EventId,
    actor: SenatorName,
    item: EventId,
    grant: EventId,
    slot: u32,
}

/// Where a grant is recorded. Its terms are in the batch.
#[derive(Deserialize)]
struct Line {
    batch: EventId,
    /// Where the log stood when the person confirmed the grant.
    since: Seq,
}

#[derive(Deserialize)]
struct Batch {
    lines: Vec<Grant>,
}

#[derive(Deserialize)]
struct Grant {
    id: EventId,
    principal: Name,
    secretary: SenatorName,
    committee: CommitteeId,
}

/// Where the request of a slot stands.
#[derive(Deserialize)]
struct Root {
    seq: Seq,
}

impl Personal {
    async fn grant(&self, id: &EventId) -> Result<(Grant, Seq), PersonalError> {
        let unknown = || PersonalError::Refused("no such personal grant".into());
        let line: Line = self
            .record(&format!("line:{id}"))
            .await?
            .ok_or_else(unknown)?;
        let batch: Option<Batch> = self.record(&format!("batch:{}", line.batch)).await?;
        let grant = batch
            .and_then(|batch| batch.lines.into_iter().find(|g| &g.id == id))
            .ok_or_else(unknown)?;
        Ok((grant, line.since))
    }

    /// The request that spent `slot`. Its place is looked for in the log if
    /// the sender stopped before it recorded it.
    async fn root(
        &self,
        grant: &Grant,
        slot: u32,
        since: Seq,
    ) -> Result<Option<Seq>, PersonalError> {
        let recorded: Option<Root> = self.record(&format!("root:{}:{slot}", grant.id)).await?;
        if let Some(root) = recorded {
            return Ok(Some(root.seq));
        }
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
            let found = page.iter().find(|event| {
                event.thread.is_none()
                    && ExecutionAuthPayload::of(event).is_some_and(|auth| {
                        matches!(auth.mode, ExecutionAuthMode::PersonalSecretary {
                            ref grant_id, slot: spent, ..
                        } if grant_id == &grant.id && spent == slot)
                    })
            });
            if let Some(event) = found {
                return Ok(Some(event.seq));
            }
        }
    }
}

pub(super) struct Replies {
    observer: Arc<Observation>,
    index: Mutex<Option<Index>>,
    // Serialize push and hook handoffs, including across a cache rebuild.
    accepted: Arc<Mutex<Option<String>>>,
}

#[derive(Default)]
struct Index {
    changes: Option<broadcast::Receiver<()>>,
    projects: BTreeMap<CommitteeId, Project>,
    pending: BTreeMap<(CommitteeId, Seq, EventId), PersonalReply>,
}

#[derive(Default)]
struct Project {
    through: Seq,
    roots: BTreeMap<Seq, RootState>,
}

struct RootState {
    reminder: SecretaryReminder,
    last: Option<StatusPayload>,
}

impl RootState {
    fn change(&mut self, event: &Event) -> Option<ReplyChange> {
        // What the secretary itself wrote is no news to it, but its status
        // is still what a later one is compared with.
        let own = event.from == Address::senator(&self.reminder.to);
        self.changed(event).filter(|_| !own)
    }

    fn changed(&mut self, event: &Event) -> Option<ReplyChange> {
        if event.kind == Kind::Answer {
            return Some(ReplyChange::Answer);
        }
        let status = StatusPayload::of(event)?;
        if self.last.as_ref() == Some(&status) {
            return None;
        }
        let change = if status.awaiting_acceptance {
            ReplyChange::AwaitingAcceptance
        } else if status.state == StatusState::Suspended || status.escalated_to.is_some() {
            ReplyChange::Blocked
        } else if status.state == StatusState::Processing && self.last.is_none() {
            ReplyChange::TakenUp
        } else {
            ReplyChange::Revised
        };
        self.last = Some(status);
        Some(change)
    }
}

fn key(reply: &PersonalReply) -> String {
    format!("{PREFIX}ack:{}:{}", reply.committee, reply.seq)
}

impl Index {
    async fn load(desk: &Personal, observer: &Observation) -> Result<Self, PersonalError> {
        let mut index = Index::default();
        let person = desk.person()?.into_name();
        let principal =
            SenatorName::new(person.clone()).map_err(|e| PersonalError::Invalid(e.to_string()))?;
        let operations = desk
            .store
            .registry(&format!("{PREFIX}operation:"))
            .await
            .map_err(stored)?;
        for (_, value) in operations {
            let sent: Operation = decode(value)?;
            let (grant, since) = desk.grant(&sent.grant).await?;
            if grant.principal != person || grant.secretary != sent.actor {
                continue;
            }
            let Some(root) = desk.root(&grant, sent.slot, since).await? else {
                continue;
            };
            index
                .projects
                .entry(grant.committee)
                .or_default()
                .roots
                .insert(
                    root,
                    RootState {
                        reminder: SecretaryReminder {
                            principal: principal.clone(),
                            to: sent.actor,
                            item: sent.item,
                            id: sent.operation,
                        },
                        last: None,
                    },
                );
        }
        if !index.projects.is_empty() {
            index.changes = Some(observer.changes(Some(&index.projects.keys().cloned().collect())));
            index.refresh(desk, true).await?;
        }
        Ok(index)
    }

    async fn refresh(&mut self, desk: &Personal, replay: bool) -> Result<(), PersonalError> {
        for (committee, project) in &mut self.projects {
            let head = desk.store.head(committee).await.map_err(stored)?;
            let mut events = Vec::new();
            if replay {
                for root in project.roots.keys() {
                    events.extend(desk.store.thread(committee, *root).await.map_err(stored)?);
                }
            } else {
                while project.through < head {
                    let page = desk
                        .store
                        .read(committee, project.through, PAGE)
                        .await
                        .map_err(stored)?;
                    let Some(last) = page.last() else {
                        return Err(PersonalError::Unknown("missing committee events".into()));
                    };
                    project.through = last.seq;
                    events.extend(page.into_iter().filter(|e| {
                        e.thread
                            .is_some_and(|root| project.roots.contains_key(&root))
                    }));
                }
            }
            project.through = head;
            events.sort_by_key(|event| event.seq);
            for event in events {
                if event.seq > head {
                    continue;
                }
                let Some(root) = event.thread else { continue };
                let Some(state) = project.roots.get_mut(&root) else {
                    continue;
                };
                let Some(change) = state.change(&event) else {
                    continue;
                };
                let mut reminder = state.reminder.clone();
                reminder.id = event.id;
                let reply = PersonalReply {
                    reminder,
                    committee: committee.clone(),
                    root,
                    seq: event.seq,
                    change,
                };
                if desk
                    .store
                    .registry_value(&key(&reply))
                    .await
                    .map_err(stored)?
                    .is_none()
                {
                    self.pending.insert(
                        (committee.clone(), event.seq, reply.reminder.id.clone()),
                        reply,
                    );
                }
            }
        }
        Ok(())
    }
}

impl Replies {
    pub(super) fn new(observer: Arc<Observation>) -> Self {
        Self {
            observer,
            index: Mutex::default(),
            accepted: Arc::default(),
        }
    }

    async fn appointed(
        desk: &Personal,
        reminder: &SecretaryReminder,
    ) -> Result<bool, PersonalError> {
        let request = SecretaryWorkRequest {
            actor: reminder.to.clone(),
            principal: Some(reminder.principal.clone()),
            operation: SecretaryWorkOp::Members,
        };
        match ops::secretary_work::work(desk.ops.clone(), desk.person()?, Ok(request)).await {
            Ok(_) => Ok(true),
            Err(e) if e.status() == 403 => Ok(false),
            Err(e) => Err(PersonalError::Unknown(e.message().to_owned())),
        }
    }

    pub(super) async fn pending(
        &self,
        desk: &Personal,
        agents: &[SenatorName],
    ) -> Result<Vec<PersonalReply>, PersonalError> {
        // Not tied to the switch: work already sent is still answered.
        let mut cache = self.index.lock().await;
        // A cancelled or failed refresh must force a fresh replay.
        let index = match cache.take() {
            None => Index::load(desk, &self.observer).await?,
            Some(mut index) => {
                if let Some(rx) = &mut index.changes
                    && !matches!(rx.try_recv(), Err(broadcast::error::TryRecvError::Empty))
                {
                    index.refresh(desk, false).await?;
                }
                index
            }
        };
        let index = cache.insert(index);
        if agents.is_empty() || index.pending.is_empty() {
            return Ok(vec![]);
        }
        let Ok(mut accepted) = self.accepted.try_lock() else {
            return Ok(vec![]);
        };
        flush(&desk.store, &mut accepted).await?;
        let mut found = BTreeSet::new();
        let mut result = Vec::new();
        let mut done = Vec::new();
        for (id, reply) in &index.pending {
            let to = &reply.reminder.to;
            if !agents.contains(to) || found.contains(to) {
                continue;
            }
            if desk
                .store
                .registry_value(&key(reply))
                .await
                .map_err(stored)?
                .is_some()
            {
                done.push(id.clone());
                continue;
            }
            found.insert(to);
            if Self::appointed(desk, &reply.reminder).await? {
                result.push(reply.clone());
            }
        }
        for id in done {
            index.pending.remove(&id);
        }
        Ok(result)
    }

    pub(super) async fn claim(
        &self,
        desk: &Personal,
        reply: &PersonalReply,
        caller: Option<&CommitteeId>,
    ) -> Result<Option<Box<dyn ReplyDelivery>>, PersonalError> {
        if !self.index.lock().await.as_ref().is_some_and(|i| {
            i.pending.get(&(
                reply.committee.clone(),
                reply.seq,
                reply.reminder.id.clone(),
            )) == Some(reply)
        }) {
            return Ok(None);
        }
        let Ok(mut accepted) = self.accepted.clone().try_lock_owned() else {
            return Ok(None);
        };
        flush(&desk.store, &mut accepted).await?;
        let key = key(reply);
        if desk
            .store
            .registry_value(&key)
            .await
            .map_err(stored)?
            .is_some()
        {
            return Ok(None);
        }
        let readable = {
            // Same person's committee access as the bridge's thread reader.
            let query = sins::api::EventsQuery {
                after: Seq(reply.root.0 - 1),
                limit: Some(1),
            };
            match procedure::invoke(
                &desk.ops,
                &desk.person()?,
                caller,
                procedure::Page(reply.committee.clone(), Ok(query)),
            )
            .await
            {
                Ok(page) => page.events.first().is_some_and(|e| e.seq == reply.root),
                Err(e) if matches!(e.status(), 403 | 404) => false,
                Err(e) => return Err(PersonalError::Unknown(e.message().to_owned())),
            }
        };
        if !Self::appointed(desk, &reply.reminder).await? {
            return Ok(None);
        }
        Ok(Some(Box::new(Delivery {
            readable,
            key,
            accepted,
            store: desk.store.clone(),
        })))
    }
}

struct Delivery {
    readable: bool,
    key: String,
    accepted: OwnedMutexGuard<Option<String>>,
    store: Arc<dyn LogStore>,
}

async fn flush(
    store: &Arc<dyn LogStore>,
    accepted: &mut Option<String>,
) -> Result<(), PersonalError> {
    if let Some(key) = accepted {
        // Insert-if-absent. A lost response may leave the key already present.
        store
            .insert_registry(key, serde_json::Value::Bool(true))
            .await
            .map_err(stored)?;
        *accepted = None;
    }
    Ok(())
}

#[async_trait]
impl ReplyDelivery for Delivery {
    fn readable(&self) -> bool {
        self.readable
    }
    async fn acknowledge(mut self: Box<Self>) -> Result<(), PersonalError> {
        *self.accepted = Some(self.key);
        flush(&self.store, &mut self.accepted).await
    }
}
