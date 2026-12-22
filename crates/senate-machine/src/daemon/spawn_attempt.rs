//! Durable receipt for one hosted spawn. The preparing state is safe to
//! retry. Once creation may have started, only a recorded receipt can tell
//! us which session it produced.

use serde::{Deserialize, Serialize};
use uuid::{Uuid, Version};

use super::host_policy::{ChairTerm, HostAuthority, SpawnInput, SpawnOrder};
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
    // Publication committed. Registration follow-up has not yet been saved.
    Bound(Box<SpawnReply>),
    Created(Box<SpawnReply>),
}

#[derive(Deserialize, Serialize)]
struct WorkerCaller {
    selector: SessionSelector,
    remote: Option<ipc::RemoteSpawnCaller>,
    term: ChairTerm,
}

#[derive(Deserialize, Serialize)]
struct Record {
    // Preserve the original session restrictions, including managed ACP
    // and external secretary scope, when a queue poll resumes publication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    caller: Option<WorkerCaller>,
    // Stable IDs for open steps. Duty clears on a definitive result.
    // Task keeps its ID on success (request is its receipt).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    duty: Option<EventId>,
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

impl SpawnAttempt {
    pub(super) fn bind_worker(
        &mut self,
        store: &Store,
        reply: &SpawnReply,
    ) -> Result<(), IpcError> {
        let order = &self.record.order;
        // Role appointments have their own confirmation paths. A worker
        // retry must never reissue an appointment.
        if order.chair || order.secretary {
            return Ok(());
        }
        if order
            .duty
            .as_ref()
            .is_some_and(|d| !senate_core::duty::normalize(d).is_empty())
        {
            self.record.duty = Some(EventId::new());
        }
        if order.prompt.as_ref().is_some_and(|p| !p.trim().is_empty()) {
            self.record.task.get_or_insert_with(EventId::new);
        }
        self.advance(store, Phase::Bound(Box::new(reply.clone())))
    }

    pub(super) fn task_id(&self) -> Option<EventId> {
        self.record.task.clone()
    }

    fn save_phase(&mut self, store: &Store) -> Result<(), IpcError> {
        let next = serde_json::to_string(&self.record).map_err(IpcError::internal)?;
        // The listener may have been restarted while its old connection
        // handler was still active. Only the handler that claims Prepared
        // durably can cross the creation boundary.
        let saved = if matches!(self.record.phase, Phase::Bound(_)) {
            store.bind_spawn_attempt(&self.id, &self.saved, &next, &self.record.order.committee)
        } else {
            store.advance_spawn_attempt(&self.id, &self.saved, &next)
        };
        if !saved.map_err(internal)? {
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
        if let Phase::Waiting {
            selector,
            remote,
            term,
            ..
        } = &self.record.phase
        {
            self.record.caller = Some(WorkerCaller {
                selector: selector.clone(),
                remote: remote.clone(),
                term: term.clone(),
            });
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

    async fn saved_authority(&self, record: &Record) -> Result<HostAuthority, IpcError> {
        let committee = &record.order.committee;
        let auth = if let Some(caller) = &record.caller {
            let selector = self.queued_caller(
                &caller.selector,
                committee,
                caller
                    .term
                    .as_ref()
                    .filter(|_| caller.remote.is_none())
                    .map(|t| &t.0),
            )?;
            let auth = self
                .authorize_spawn_inner(&selector, caller.remote.as_ref(), true)
                .await?;
            if auth.term() != caller.term {
                return Err(appointment_changed());
            }
            auth
        } else {
            if record.appointment.is_some() {
                return Err(appointment_changed());
            }
            self.authorize_spawn_inner(&SessionSelector::default(), None, true)
                .await?
        };
        auth.check_target(committee, false)?;
        Ok(auth)
    }

    async fn task_receipt(
        &self,
        committee: &CommitteeId,
        id: &EventId,
    ) -> Result<Option<Seq>, IpcError> {
        let id = id.to_string();
        let mut after = Seq::ZERO;
        loop {
            let page = self
                .api
                .events(committee, after, Some(api::MAX_PAGE))
                .await
                .map_err(server_error)?;
            for value in &page.events {
                if value["id"].as_str() == Some(id.as_str()) {
                    return client::seq_of(value)
                        .map(Some)
                        .ok_or_else(|| IpcError::new(codes::SERVER, "Unknown task receipt"));
                }
            }
            if !page.has_more {
                return Ok(None);
            }
            after = page
                .events
                .iter()
                .filter_map(client::seq_of)
                .max()
                .filter(|s| *s > after)
                .ok_or_else(|| IpcError::new(codes::SERVER, "Incomplete task history"))?;
        }
    }

    async fn followup_notice(
        &self,
        committee: &CommitteeId,
        id: &str,
        body: String,
    ) -> Result<(), IpcError> {
        let note = NewEvent::new(committee.clone(), Kind::Note, self.person(), body)
            .with_id(EventId::derived(0, &format!("spawn-task-refused-{id}")))
            .to(Address::Chair);
        self.store.queue_host_notice(&note).map_err(internal)?;
        self.flush_host_notices().await;
        Ok(())
    }

    async fn resume_worker(
        &self,
        attempt: &mut SpawnAttempt,
        auth: Result<&HostAuthority, IpcError>,
    ) -> Result<SpawnReply, IpcError> {
        let mut reply = match &attempt.record.phase {
            Phase::Bound(r) => r.as_ref().clone(),
            Phase::Created(r)
                if attempt.record.duty.is_some()
                    || (attempt.record.task.is_some() && r.request.is_none()) =>
            {
                r.as_ref().clone()
            }
            Phase::Created(r) => return Ok(r.as_ref().clone()),
            _ => return Err(spawn_outcome_unknown(&attempt.id, "missing worker binding")),
        };
        let paths = Paths::new(&self.home);
        let live = if let Some(host) = self
            .store
            .session_host(&reply.session_id)
            .map_err(internal)?
        {
            let running = crate::host::running(&paths, &host).map_err(IpcError::internal)?;
            // The unit fixture exits on acknowledgement instead of hosting a terminal.
            #[cfg(test)]
            let running = running
                || (self.scope_fixture && !crate::host::awaiting_publication(&paths, &host));
            if running && crate::host::awaiting_publication(&paths, &host) {
                return Err(IpcError::new(
                    codes::SERVER,
                    "Worker publication pending / 正在等待执行者完成登记",
                ));
            }
            running
        } else {
            false
        } || self
            .store
            .sleeping_phase(&reply.session_id)
            .map_err(internal)?
            .is_some();
        if !live {
            if let Some(id) = &attempt.record.task
                && reply.request.is_none()
            {
                reply.request = self.task_receipt(&reply.committee, id).await?;
            }
            let body = if reply.request.is_some() {
                self.locale.pick(
                    format!("{} 的任务已提交，执行者已停止。", reply.senator),
                    format!("{} stopped after its task was sent.", reply.senator),
                )
            } else {
                self.locale.pick(
                    format!("{} 在首项任务前已停止。", reply.senator),
                    format!("{} stopped before its first task.", reply.senator),
                )
            };
            self.followup_notice(&reply.committee, &attempt.id, body.clone())
                .await?;
            reply.warnings.push(body);
            attempt.record.task = None;
            attempt.record.duty = None;
            attempt.record_created(&self.store, &reply)?;
            return Ok(reply);
        }
        self.finish_worker(attempt, auth).await
    }

    pub(super) async fn resume_followups(&self) -> Result<(), IpcError> {
        use futures::StreamExt;
        let pending = self.store.due_followups().map_err(internal)?;
        futures::stream::iter(pending)
            .for_each_concurrent(8, |id| async move {
                let Some(_guard) = self.spawn_attempts.try_enter(&id) else {
                    return;
                };
                if let Err(error) = self.resume_one(&id).await {
                    tracing::warn!(%id,%error,"worker follow-up");
                    let _ = self.store.settle_followup(&id, true);
                }
            })
            .await;
        Ok(())
    }

    async fn resume_one(&self, id: &str) -> Result<(), IpcError> {
        let Some((committee, expires, saved)) = self.store.due_followup(id).map_err(internal)?
        else {
            return Ok(());
        };
        let committee = committee.parse().map_err(IpcError::internal)?;
        let outcome = if expires <= chrono::Utc::now().timestamp_millis() {
            Err(expired(id))
        } else if let Ok(record) = serde_json::from_str::<Record>(&saved) {
            let mut attempt = SpawnAttempt {
                id: id.into(),
                record,
                expires,
                saved,
            };
            let auth = self.saved_authority(&attempt.record).await;
            Box::pin(self.resume_worker(&mut attempt, auth.as_ref().map_err(Clone::clone)))
                .await
                .map(|_| ())
        } else {
            Err(IpcError::internal("corrupt launch record"))
        };
        if let Err(error) = outcome {
            if matches!(error.code.as_str(), codes::SERVER | codes::MACHINE_OFFLINE) {
                return Err(error);
            }
            self.followup_notice(
                &committee,
                id,
                self.locale.pick(
                    format!("启动 {id} 的后续步骤已停止，请核对任务。{error}"),
                    format!("Follow-up for launch {id} stopped. Check the task. {error}"),
                ),
            )
            .await?;
        }
        self.store.settle_followup(id, false).map_err(internal)
    }

    /// The same continuation runs at publication, on a same-ID retry and
    /// on queue polls. Each write uses the ID saved before its first send.
    pub(super) async fn finish_worker(
        &self,
        attempt: &mut SpawnAttempt,
        authority: Result<&HostAuthority, IpcError>,
    ) -> Result<SpawnReply, IpcError> {
        let mut reply = match &attempt.record.phase {
            Phase::Bound(reply) => {
                let mut reply = reply.as_ref().clone();
                if attempt.record.duty.is_none() {
                    reply
                        .warnings
                        .extend(self.check_seat_duty(None).ok().flatten());
                }
                self.refresh_spawn_display(&mut reply).await;
                attempt.record_created(&self.store, &reply)?;
                reply
            }
            Phase::Created(reply) => reply.as_ref().clone(),
            _ => return Err(spawn_outcome_unknown(&attempt.id, "no session receipt")),
        };
        if attempt.record.duty.is_none()
            && (reply.request.is_some() || attempt.record.task.is_none())
        {
            return Ok(reply);
        }
        let authority = match authority {
            Ok(auth)
                if auth.appointment == attempt.record.appointment
                    && auth.actor() == attempt.record.actor =>
            {
                self.check_appointment(&reply.committee, auth.appointment.as_ref())
                    .await
                    .map(|guard| (auth, guard))
            }
            Ok(_) => Err(appointment_changed()),
            Err(error) => Err(error),
        };
        // Duty has no writer-side term check. Keep the lock through that
        // append only. The task writer compares expected_appointment.
        let (auth, guard) = match authority {
            Ok((auth, guard)) => (Some(auth), guard),
            Err(error)
                if matches!(
                    error.code.as_str(),
                    codes::NOT_PRESIDING
                        | codes::NOT_CHAIRING
                        | codes::BAD_REQUEST
                        | codes::NO_SESSION
                        | codes::NOT_JOINED
                ) =>
            {
                reply.warnings.push(error.message);
                (None, None)
            }
            Err(error) => return Err(error),
        };
        if let Some(id) = attempt.record.duty.clone() {
            if let Some(auth) = auth {
                let duty = attempt
                    .record
                    .order
                    .duty
                    .as_deref()
                    .ok_or_else(|| spawn_outcome_unknown(&attempt.id, "missing duty"))?;
                match self
                    .post_spawn_duty(auth, &reply, senate_core::duty::normalize(duty), id)
                    .await
                {
                    Ok(()) => {}
                    Err(e) if e.code == codes::BAD_REQUEST => reply.warnings.push(e.message),
                    Err(e) => return Err(e),
                }
            } else {
                reply
                    .warnings
                    .push(self.locale.pick("职责未设置。", "Duty was not set.").into());
            }
            attempt.record.duty = None;
            attempt.advance(&self.store, Phase::Created(Box::new(reply.clone())))?;
        }
        drop(guard);
        if reply.request.is_none()
            && let Some(id) = attempt.record.task.clone()
        {
            let prompt = attempt
                .record
                .order
                .prompt
                .clone()
                .ok_or_else(|| spawn_outcome_unknown(&attempt.id, "missing task"))?;
            let sent = match auth {
                Some(auth) => {
                    self.post_spawn_task(auth, &mut reply, prompt, Some(id.clone()))
                        .await
                }
                None => Err(appointment_changed()),
            };
            if let Err(error) = sent {
                if error.code != codes::BAD_REQUEST {
                    return Err(error);
                }
                if let Some(seq) = self
                    .task_receipt(&reply.committee, &id)
                    .await
                    .map_err(|e| {
                        IpcError::new(
                            codes::SERVER,
                            format!("Task receipt uncertain / 任务回执未确认: {e}"),
                        )
                    })?
                {
                    reply.request = Some(seq);
                    attempt.record_created(&self.store, &reply)?;
                    return Ok(reply);
                }
                let worker = Address::senator(&reply.senator).in_text();
                let reason = error
                    .message
                    .split_once("its prompt was not sent: ")
                    .map_or(error.message.as_str(), |(_, reason)| reason);
                let body = self.locale.pick(
                    format!("{worker} 的首项任务未提交。{reason}"),
                    format!("{worker}’s first task was not sent. {reason}"),
                );
                self.followup_notice(&reply.committee, &attempt.id, body.clone())
                    .await?;
                reply.warnings.push(body);
                attempt.record.task = None;
            }
            attempt.record_created(&self.store, &reply)?;
        }
        Ok(reply)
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
        if let Phase::Bound(reply) | Phase::Created(reply) = &record.phase {
            let _ = self
                .report_worker_start(&entry.id, reply, entry.link.as_ref())
                .await;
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
            if matches!(record.phase, Phase::Launching) {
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
        let id = ipc::canonical_spawn_id(id.to_owned());
        self.run_spawn_attempt(selector, remote, input, &id, false)
            .await
            .map_err(|error| error.with_spawn_attempt(&id))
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
                    Phase::Bound(_) | Phase::Created(_) => {
                        let mut attempt = SpawnAttempt {
                            id,
                            expires,
                            record,
                            saved: json,
                        };
                        let reply = self.resume_worker(&mut attempt, Ok(&auth)).await?;
                        self.store
                            .settle_followup(&attempt.id, false)
                            .map_err(internal)?;
                        return Ok(reply);
                    }
                }
            }
            None => {
                let record = Record {
                    caller: None,
                    duty: None,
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
        if let Phase::Bound(reply) = &attempt.record.phase {
            if (retry || link.is_some())
                && let Err(error) = self.report_worker_start(&attempt.id, reply, link).await
            {
                tracing::warn!(%error,"queued launch notice pending");
            }
            drop(permit);
            let reply = self.resume_worker(&mut attempt, Ok(&auth)).await?;
            self.store
                .settle_followup(&attempt.id, false)
                .map_err(internal)?;
            return Ok(reply);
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
