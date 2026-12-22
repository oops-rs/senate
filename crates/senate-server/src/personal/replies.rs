//! Private projection of dispatched threads. Subscribe before replay.
//! Notifications (including lag) are hints only. Log order decides.
use super::*;
use senate_core::personal::ReplyChange;
use senate_core::secretary_work::{SecretaryReminder, SecretaryWorkOp, SecretaryWorkRequest};
use sins::{Kind, StatusPayload, StatusState, engine::host::Observation};
use std::collections::{BTreeMap, BTreeSet};
use tokio::sync::{OwnedMutexGuard, broadcast};

pub(super) struct Replies {
    observer: Arc<Observation>,
    index: Mutex<Option<Index>>,
    // Serialize push and hook handoffs, including across a cache rebuild.
    accepted: Arc<Mutex<Option<String>>>,
}

#[derive(Default)]
struct Index {
    open_handovers: bool,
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
    if reply.handover.is_some() {
        return format!("{PREFIX}ack-handover:{}", reply.reminder.id);
    }
    format!("{PREFIX}ack:{}:{}", reply.committee, reply.seq)
}

impl Index {
    async fn load(desk: &Personal, observer: &Observation) -> Result<Self, PersonalError> {
        let mut index = Index::default();
        let principal = SenatorName::new(desk.person()?.into_name())
            .map_err(|e| PersonalError::Invalid(e.to_string()))?;
        for record in desk.dispatched().await? {
            let (grant, line) = desk.grant(&record.grant).await?;
            if grant.principal != desk.person()?.into_name() || grant.secretary != record.actor {
                continue;
            }
            let root = match record.root {
                Some(root) => root,
                None => {
                    // Lost dispatch response, possibly even before record_root.
                    let Some(event) = desk.find_root(&grant, record.slot, line.since).await? else {
                        continue;
                    };
                    event.seq
                }
            };
            index
                .projects
                .entry(record.committee)
                .or_default()
                .roots
                .insert(
                    root,
                    RootState {
                        reminder: SecretaryReminder {
                            principal: principal.clone(),
                            to: record.actor,
                            item: record.item,
                            id: record.operation,
                        },
                        last: None,
                    },
                );
        }
        if !index.projects.is_empty() {
            index.changes = Some(observer.changes(Some(&index.projects.keys().cloned().collect())));
            index.refresh(desk, true).await?;
        }
        index.refresh_handovers(desk).await?;
        Ok(index)
    }

    async fn refresh_handovers(&mut self, desk: &Personal) -> Result<(), PersonalError> {
        // Delivery acknowledges a reminder, not the decision. Keep checking
        // open goals even after delivery or while the secretary is asleep.
        let open = desk.pending_handovers().await?;
        self.open_handovers = !open.is_empty();
        self.pending
            .retain(|_, r| r.change != ReplyChange::Handover);
        for reply in open {
            self.pending.insert(
                (
                    reply.committee.clone(),
                    reply.seq,
                    reply.reminder.id.clone(),
                ),
                reply,
            );
        }
        Ok(())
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
                    handover: None,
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

    pub(super) async fn invalidate(&self) {
        *self.index.lock().await = None;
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
                if index.open_handovers {
                    index.refresh_handovers(desk).await?;
                }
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
            if reply.change == ReplyChange::Handover && !desk.handover_pending(reply).await? {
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
        let readable = if reply.handover.is_some() {
            desk.handover_pending(reply).await?
        } else {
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
        if reply.change == ReplyChange::Handover && !readable {
            return Ok(None);
        }
        Ok(Some(Box::new(Delivery {
            handover: (reply.change == ReplyChange::Handover)
                .then(|| (desk.clone(), reply.clone())),
            readable,
            key,
            accepted,
            store: desk.store.clone(),
        })))
    }
}

struct Delivery {
    handover: Option<(Personal, PersonalReply)>,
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
        if let Some((desk, reply)) = self.handover {
            desk.delivered(&reply).await?;
        }
        *self.accepted = Some(self.key);
        flush(&self.store, &mut self.accepted).await
    }
}
