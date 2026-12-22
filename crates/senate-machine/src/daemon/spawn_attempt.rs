//! Durable receipt for one hosted spawn. The preparing state is safe to
//! retry. Once creation may have started, only a recorded receipt can tell
//! us which session it produced.

use serde::{Deserialize, Serialize};
use uuid::{Uuid, Version};

use super::host_policy::{ChairTerm, SpawnInput, SpawnOrder};
use super::*;
use crate::ipc::{SpawnReply, spawn_outcome_unknown};

const LIFETIME_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const CLOCK_SKEW_MS: i64 = 60 * 1000;

#[derive(Deserialize, Serialize)]
enum Phase {
    Prepared,
    Waiting {
        selector: SessionSelector,
        remote: Option<ipc::RemoteSpawnCaller>,
        term: ChairTerm,
        #[serde(default)]
        queued: bool,
    },
    Withdrawn,
    Launching,
    Created(Box<SpawnReply>),
}

#[derive(Deserialize, Serialize)]
struct Record {
    // With a Created receipt and request=None this task still needs posting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task: Option<EventId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    appointment: Option<EventId>,
    actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input: Option<SpawnInput>,
    order: SpawnOrder,
    phase: Phase,
}

pub(super) struct SpawnAttempt {
    id: String,
    expires: i64,
    record: Record,
    saved: String,
}

impl Record {
    /// The worker started but its first task has no receipt yet.
    fn task_pending(&self) -> bool {
        self.task.is_some()
            && matches!(&self.phase, Phase::Created(reply) if reply.request.is_none())
    }
}

impl SpawnAttempt {
    pub(super) fn task_id(&self) -> Option<EventId> {
        self.record.task.clone()
    }

    fn save_phase(&mut self, store: &Store) -> Result<(), IpcError> {
        let next = serde_json::to_string(&self.record).map_err(IpcError::internal)?;
        // The listener may have been restarted while its old connection
        // handler was still active. Only the handler that claims Prepared
        // durably can cross the creation boundary.
        if !store
            .advance_spawn_attempt(&self.id, &self.saved, &next)
            .map_err(internal)?
        {
            return Err(changed(&self.id));
        }
        self.saved = next;
        Ok(())
    }

    fn advance(&mut self, store: &Store, next: Phase) -> Result<(), IpcError> {
        let previous = std::mem::replace(&mut self.record.phase, next);
        if let Err(error) = self.save_phase(store) {
            self.record.phase = previous;
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn begin_launch(&mut self, store: &Store) -> Result<(), IpcError> {
        if self.expires <= chrono::Utc::now().timestamp_millis() {
            return Err(expired(&self.id));
        }
        self.advance(store, Phase::Launching)
    }

    pub(super) fn record_created(
        &mut self,
        store: &Store,
        reply: &SpawnReply,
    ) -> Result<(), IpcError> {
        if matches!(&self.record.phase, Phase::Created(saved) if saved.as_ref() == reply) {
            return Ok(());
        }
        self.advance(store, Phase::Created(Box::new(reply.clone())))
    }
}

fn expired(id: &str) -> IpcError {
    IpcError::new(
        codes::SPAWN_OUTCOME_UNKNOWN,
        format!(
            "Spawn outcome unknown (attempt {id}): the seven-day retry window has expired. \
             Check `senate session list`."
        ),
    )
}

fn appointment_changed() -> IpcError {
    IpcError::bad_request("The chair's appointment changed / 主席任期已变更")
}

fn changed(id: &str) -> IpcError {
    spawn_outcome_unknown(id, "the journal changed while processing this attempt")
}

fn same_term(original: &ChairTerm, current: &ChairTerm) -> bool {
    original == current
}

#[test]
fn worker_limit_reappointment_cannot_resume_an_old_term() {
    let chair: SenatorName = "lead".parse().unwrap();
    let original = Some((chair.clone(), Some(EventId::new())));
    assert!(same_term(&original, &original));
    assert!(!same_term(&original, &None));
    assert!(!same_term(
        &original,
        &Some((chair.clone(), Some(EventId::new())))
    ));
    assert!(!same_term(&Some((chair, None)), &original));
}

impl Shared {
    async fn report_worker_start(
        &self,
        id: &str,
        reply: &SpawnReply,
        link: Option<&workers::Link>,
    ) -> Result<(), IpcError> {
        if let Some(link) = link {
            let worker = &reply.senator;
            let parent = link.parent;
            let body=self.locale.pick(
                format!("排队任务 {id} 已启动 {worker}，父请求 #{parent}。任务尚未提交。用 spawn file 和此 attempt_id 提交。"),
                format!("Queued launch {id} started {worker} for parent #{parent}. Task not filed. Use spawn file with this attempt_id.")
            );
            let mut event = NewEvent::new(reply.committee.clone(), Kind::Note, self.person(), body)
                .to(Address::senator(&link.chair))
                .in_thread(parent);
            event.id = link.notice.clone();
            self.store.queue_host_notice(&event).map_err(internal)?;
        }
        self.worker_started(
            id.to_string(),
            reply.senator.clone(),
            reply.session_id.clone(),
        )
        .await?;
        if link.is_some() {
            self.flush_host_notices().await;
        }
        Ok(())
    }

    pub(super) fn queued_caller(
        &self,
        selector: &SessionSelector,
        committee: &CommitteeId,
        chair: Option<&SenatorName>,
    ) -> Result<SessionSelector, IpcError> {
        // A restarted chair can have a new native session. Only consider
        // a unique live replacement on this committee, then run the normal
        // current role, term and project trust checks with that session.
        let mut caller = selector.clone();
        if let Some(chair) = chair
            && !self
                .resolve_with_activity(selector, false)
                .is_ok_and(|s| s.is_live() && &s.agent == chair)
        {
            let sessions = self.store.live_sessions().map_err(internal)?;
            let mut matching = sessions
                .iter()
                .filter(|s| &s.agent == chair && s.committee() == Some(committee));
            if let Some(s) = matching.next()
                && matching.next().is_none()
            {
                caller = SessionSelector {
                    session_id: Some(s.session_id.clone()),
                    claude_pid: None,
                };
            }
        }
        Ok(caller)
    }

    /// Post the saved first task of a queued worker again, with the same
    /// event ID and only under the appointment that started it.
    async fn post_queued_task(
        &self,
        entry: &workers::Entry,
        record: Record,
        saved: String,
    ) -> Result<(), IpcError> {
        let (Some(chair), Some(prompt), Phase::Created(reply)) =
            (entry.asker(), record.order.prompt.clone(), &record.phase)
        else {
            return Err(IpcError::bad_request("No saved task / 未找到任务"));
        };
        let mut reply = reply.as_ref().clone();
        let auth = self
            .authorize_spawn_inner(
                &SessionSelector::default(),
                Some(&ipc::RemoteSpawnCaller::Session {
                    senator: chair,
                    committee: Some(entry.committee.clone()),
                    managed_acp: false,
                }),
                true,
            )
            .await?;
        if auth.appointment != record.appointment {
            return Err(appointment_changed());
        }
        let task = record.task.clone();
        self.post_spawn_task(&auth, &mut reply, prompt, task)
            .await?;
        SpawnAttempt {
            id: entry.id.clone(),
            expires: i64::MAX,
            record,
            saved,
        }
        .record_created(&self.store, &reply)
    }

    /// Finish a queue entry whose worker started without its first task.
    /// A server that does not answer keeps the entry for the next poll.
    async fn finish_queued_task(&self, entry: workers::Entry, record: Record, saved: String) {
        let Phase::Created(reply) = &record.phase else {
            return;
        };
        let reply = reply.clone();
        if let Err(error) = self.post_queued_task(&entry, record, saved).await {
            if matches!(error.code.as_str(), codes::SERVER | codes::MACHINE_OFFLINE) {
                return;
            }
            // Whoever chairs now decides what this worker does next.
            let worker = Address::senator(&reply.senator).in_text();
            let body = self.locale.pick(
                format!("{worker} 已启动，但首项任务未提交。{}", error.message),
                format!(
                    "{worker} started, but its first task was not sent. {}",
                    error.message
                ),
            );
            let note = NewEvent::new(entry.committee.clone(), Kind::Note, self.person(), body)
                .to(Address::Chair);
            if self.store.queue_host_notice(&note).is_err() {
                return;
            }
        }
        let _ = self
            .report_worker_start(&entry.id, &reply, entry.link.as_ref())
            .await;
        self.flush_host_notices().await;
    }

    pub(super) async fn retry_worker(&self, entry: workers::Entry) {
        // The launch lock covers begin_launch through durable creation.
        // Seeing Launching under it means the writer has gone away.
        let guard = self.spawn_attempts.enter(&entry.id).await;
        let saved = self.store.spawn_attempt(&entry.id);
        let json = match saved {
            Ok(Some(json)) => json,
            Ok(None) => {
                let _ = self.worker_receipt_missing(entry.id).await;
                return;
            }
            Err(error) => {
                tracing::warn!(%error,"reading queued worker");
                return;
            }
        };
        let Ok(mut record) = serde_json::from_str::<Record>(&json) else {
            return;
        };
        if record.task_pending() {
            self.finish_queued_task(entry, record, json).await;
            return;
        }
        drop(guard);
        let Phase::Waiting {
            selector,
            remote,
            term,
            ..
        } = &record.phase
        else {
            if let Phase::Created(reply) = &record.phase {
                let _ = self
                    .report_worker_start(&entry.id, reply, entry.link.as_ref())
                    .await;
            } else if matches!(record.phase, Phase::Launching) {
                let _ = self.worker_unknown(entry.id).await;
            } else if !matches!(record.phase, Phase::Prepared) {
                let _ = self.remove_waiter(entry.id).await;
            }
            return;
        };
        let Some(input) = record.input.clone() else {
            return;
        };
        let Ok(caller) = self.queued_caller(
            selector,
            &entry.committee,
            term.as_ref().filter(|_| remote.is_none()).map(|t| &t.0),
        ) else {
            return;
        };
        if let Err(error) = self
            .run_spawn_attempt(&caller, remote.as_ref(), input, &entry.id, true)
            .await
        {
            if matches!(
                error.code.as_str(),
                "worker_waiting" | codes::SERVER | codes::MACHINE_OFFLINE
            ) {
                return;
            }
            if error.code == codes::SPAWN_OUTCOME_UNKNOWN {
                let _ = self.worker_receipt_missing(entry.id).await;
                return;
            }
            record.phase = Phase::Withdrawn;
            if let Ok(next) = serde_json::to_string(&record)
                && self
                    .store
                    .advance_spawn_attempt(&entry.id, &json, &next)
                    .unwrap_or(false)
            {
                let _ = self.remove_waiter(entry.id.clone()).await;
                let body = self.locale.pick(
                    format!("排队任务 {} 已取消。{}", entry.id, error.message),
                    format!("Queued worker {} dropped. {}", entry.id, error.message),
                );
                let mut event = NewEvent::new(
                    entry.committee.clone(),
                    Kind::Note,
                    Address::senior(&self.config.person),
                    body,
                );
                if let Some(link) = &entry.link {
                    event = event
                        .in_thread(link.parent)
                        .to(Address::senator(&link.chair));
                } else if let Some(name) = entry.asker() {
                    event = event.to(Address::senator(&name));
                }
                if self.store.queue_host_notice(&event).is_ok() {
                    self.flush_host_notices().await;
                }
            }
        }
    }

    pub(super) async fn on_spawn_attempt(
        &self,
        selector: &SessionSelector,
        remote: Option<&ipc::RemoteSpawnCaller>,
        input: SpawnInput,
        id: &str,
    ) -> Result<SpawnReply, IpcError> {
        self.run_spawn_attempt(selector, remote, input, id, false)
            .await
    }

    async fn run_spawn_attempt(
        &self,
        selector: &SessionSelector,
        remote: Option<&ipc::RemoteSpawnCaller>,
        input: SpawnInput,
        id: &str,
        from_queue: bool,
    ) -> Result<SpawnReply, IpcError> {
        let id = Uuid::parse_str(id)
            .ok()
            .filter(|id| id.get_version() == Some(Version::SortRand))
            .ok_or_else(|| IpcError::bad_request("spawn attempt ID must be a UUIDv7"))?;
        // UUIDv7's first 48 bits are its Unix timestamp in milliseconds.
        let created = i64::try_from(id.as_u128() >> 80).map_err(IpcError::internal)?;
        let expires = created + LIFETIME_MS;
        let id = id.to_string();

        // Wait for an in-flight launch before checking the caller and its
        // journal. The connection handler finishes even if its client leaves.
        let _guard = self.spawn_attempts.enter(&id).await;
        let auth = self
            .authorize_spawn_inner(selector, remote, from_queue)
            .await?;
        auth.check_target(&input.committee, input.chair || input.secretary)?;
        let actor = auth.actor();

        let saved = self.store.spawn_attempt(&id).map_err(|error| {
            spawn_outcome_unknown(&id, format!("the journal could not be read: {error}"))
        })?;
        let now = chrono::Utc::now().timestamp_millis();
        if expires <= now {
            return Err(expired(&id));
        }
        if created > now + CLOCK_SKEW_MS {
            return Err(IpcError::bad_request(
                "spawn attempt ID is dated in the future",
            ));
        }
        let person = remote.is_none() && *selector == SessionSelector::default();
        let pending = |queued| Phase::Waiting {
            selector: selector.clone(),
            remote: remote.cloned(),
            term: auth.term(),
            queued,
        };
        let (record, saved) = match saved {
            Some(json) => {
                let record: Record = serde_json::from_str(&json).map_err(|error| {
                    spawn_outcome_unknown(
                        &id,
                        format!("the journal receipt is unreadable: {error}"),
                    )
                })?;
                let same_input = match &record.input {
                    Some(original) => original == &input,
                    // Older receipts recorded the concrete order only, and
                    // no review mode: the person's has no part in whether
                    // this is the same spawn.
                    None => {
                        input.profile.is_none()
                            && self.resolve_spawn_order(input).is_ok_and(|order| {
                                SpawnOrder {
                                    review_mode: record.order.review_mode,
                                    ..order
                                } == record.order
                            })
                    }
                };
                if record.actor == actor && record.appointment != auth.appointment {
                    return Err(appointment_changed());
                }
                if record.actor != actor || !same_input {
                    return Err(IpcError::bad_request(
                        "this spawn attempt ID belongs to a different caller or spawn order",
                    ));
                }
                match &record.phase {
                    Phase::Prepared => (record, json),
                    Phase::Waiting { term, .. } if same_term(term, &auth.term()) => (record, json),
                    Phase::Waiting { .. } | Phase::Withdrawn => {
                        return Err(IpcError::bad_request(
                            "Worker request withdrawn or chair changed / 已撤回请求或主席已换任",
                        ));
                    }
                    Phase::Launching => {
                        return Err(spawn_outcome_unknown(
                            &id,
                            "no session receipt was recorded",
                        ));
                    }
                    Phase::Created(reply) => {
                        let mut reply = reply.as_ref().clone();
                        if reply.request.is_none() && record.appointment.is_some() {
                            let (Some(prompt), Some(task)) =
                                (record.order.prompt.clone(), record.task.clone())
                            else {
                                return Err(spawn_outcome_unknown(
                                    &id,
                                    "worker started without a first task receipt or a stable task ID",
                                ));
                            };
                            let mut attempt = SpawnAttempt {
                                id,
                                expires,
                                record,
                                saved: json,
                            };
                            self.post_spawn_task(&auth, &mut reply, prompt, Some(task))
                                .await?;
                            attempt.record_created(&self.store, &reply)?;
                        }
                        return Ok(reply);
                    }
                }
            }
            None => {
                let record = Record {
                    task: (auth.appointment.is_some() && input.prompt.is_some()).then(EventId::new),
                    appointment: auth.appointment.clone(),
                    actor,
                    order: self.resolve_spawn_order(input.clone())?,
                    input: Some(input),
                    // If the process dies after the hub queues the attempt
                    // but before the reply, polling still has the caller.
                    phase: if person {
                        Phase::Prepared
                    } else {
                        pending(false)
                    },
                };
                let json = serde_json::to_string(&record).map_err(IpcError::internal)?;
                if !self
                    .store
                    .insert_spawn_attempt(&id, &json, expires)
                    .map_err(internal)?
                {
                    return Err(changed(&id));
                }
                (record, json)
            }
        };

        let mut attempt = SpawnAttempt {
            id,
            expires,
            record,
            saved,
        };
        let order = &attempt.record.order;
        let retry =
            from_queue || matches!(attempt.record.phase, Phase::Waiting { queued: true, .. });
        let permit = if order.chair || order.secretary {
            None
        } else {
            match self
                .reserve_worker(
                    &order.committee,
                    &attempt.id,
                    auth.actor(),
                    if person {
                        workers::Source::Person
                    } else if retry && remote.is_some() {
                        workers::Source::RemoteQueued
                    } else if retry {
                        workers::Source::Queued
                    } else {
                        workers::Source::Agent
                    },
                )
                .await
            {
                Ok(permit) => Some(permit),
                Err(error) => {
                    if error.code == "worker_waiting" && !retry {
                        attempt.advance(&self.store, pending(true))?;
                    }
                    return Err(error);
                }
            }
        };
        let link = permit.as_ref().and_then(|p| p.2.as_ref());
        if let Some(link) = link {
            let standing = self
                .delegation_standing(&order.committee, &link.chair, link.parent)
                .await?;
            if standing.grant != link.grant || order.prompt.is_some() {
                return Err(IpcError::bad_request("Delegation changed / 委派授权已变更"));
            }
        }
        let result = self
            .spawn_authorized(&auth, attempt.record.order.clone(), Some(&mut attempt))
            .await;
        // A queued worker still without its first task keeps its entry, so
        // the next poll posts it.
        if (link.is_some() || (retry && !attempt.record.task_pending()))
            && let Phase::Created(reply) = &attempt.record.phase
            && let Err(error) = self.report_worker_start(&attempt.id, reply, link).await
        {
            tracing::warn!(%error,"queued launch notice pending");
        }
        match result {
            Err(error)
                if error.code != codes::SPAWN_OUTCOME_UNKNOWN
                    && matches!(attempt.record.phase, Phase::Launching) =>
            {
                Err(spawn_outcome_unknown(&attempt.id, error))
            }
            result => result,
        }
    }
}
