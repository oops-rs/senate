//! The control plane serializes decisions. A node serializes reports with
//! acquiring its next permit. A report replaces only that node's previous
//! occupancy, including any permits it still holds across launch_host.
use super::*;
use serde::Deserialize;
use serde_json::Value;

type Counts = BTreeMap<CommitteeId, usize>;

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) enum Source {
    Person,
    ManualWake,
    Message,
    Agent,
    Queued,
    RemoteQueued,
    Automatic,
}

#[derive(Clone, Copy)]
pub(super) enum RestoreCause<'a> {
    Direct,
    AutoResume,
    Queued(&'a Restore),
}

#[derive(Serialize, Deserialize)]
pub(super) struct Restore {
    id: String,
    selector: SessionSelector,
    term: Option<(SenatorName, Option<EventId>)>,
    agent: SenatorName,
    session: String,
    incarnation: u64,
    model: ipc::HostedModel,
}

#[derive(Default)]
pub(super) struct Workers {
    pub(super) hub: std::sync::OnceLock<Arc<node_mode::HubLink>>,
    serial: tokio::sync::Mutex<Option<EventId>>,
    starting: Mutex<Counts>,
    ledger: Mutex<Option<Ledger>>,
}

pub(super) struct Permit<'a>(&'a Workers, CommitteeId, pub(super) Option<Link>);

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Link {
    pub chair: SenatorName,
    pub parent: Seq,
    pub grant: Seq,
    pub notice: EventId,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Brief {
    committee: CommitteeId,
    #[serde(flatten)]
    link: Link,
    prompt: String,
    worker: Option<SenatorName>,
    filed: Option<Seq>,
    expires: i64,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut counts = lock(&self.0.starting);
        if let Some(n) = counts.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                counts.remove(&self.1);
            }
        }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Entry {
    pub id: String,
    pub committee: CommitteeId,
    pub actor: String,
    pub node: String,
    pub queued_ms: i64,
    pub wake: bool,
    pub position: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<Link>,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct Ledger {
    nodes: BTreeMap<String, Counts>,
    #[serde(default)]
    unreported: BTreeSet<String>,
    /// A delayed snapshot must never release a newer grant.
    #[serde(default)]
    versions: BTreeMap<String, EventId>,
    line: Vec<Entry>,
    /// The target may lose the grant response. Keep the head recoverable
    /// until it acknowledges launch or the attempt journal is terminal.
    #[serde(default)]
    claimed: BTreeSet<String>,
    #[serde(default)]
    cancelled: Vec<Entry>,
    #[serde(default)]
    briefs: BTreeMap<String, Brief>,
}

#[derive(Serialize, Deserialize)]
enum Action {
    Stage(String, Brief),
    Started(String, SenatorName),
    Filed(String, SenatorName, Seq),
    Start {
        id: String,
        committee: CommitteeId,
        actor: String,
        source: Source,
    },
    Inspect {
        committee: CommitteeId,
        actor: String,
        cancel: Option<String>,
    },
    Poll,
    Remove(String),
}

#[derive(Default, Serialize, Deserialize)]
struct Outcome {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<EventId>,
    #[serde(default)]
    resync: bool,
    waiting: Vec<Entry>,
    held: BTreeMap<String, usize>,
    unreported: BTreeSet<String>,
    briefs: BTreeMap<String, Brief>,
    link: Option<Link>,
}

impl Ledger {
    fn apply(
        &mut self,
        node: &str,
        action: Action,
        local: &Counts,
        config: &BridgeConfig,
        now: i64,
    ) -> Result<Outcome, IpcError> {
        let mut reply = Outcome::default();
        let count = |committee: &CommitteeId| {
            local.get(committee).copied().unwrap_or_default()
                + self
                    .nodes
                    .values()
                    .filter_map(|v| v.get(committee))
                    .sum::<usize>()
        };
        let free = |committee: &CommitteeId| {
            self.unreported.is_empty()
                && count(committee)
                    < config
                        .worker_limits
                        .get(committee.as_str())
                        .map_or(8, |v| v.get())
        };
        let missing = || IpcError::bad_request("No matching waiting worker / 没有相符的排队任务");
        self.briefs
            .retain(|id, b| b.expires > now || self.line.iter().any(|e| &e.id == id));
        match action {
            Action::Stage(id, brief) => {
                if let Some(old) = self.briefs.get(&id) {
                    if old.committee != brief.committee
                        || old.link.chair != brief.link.chair
                        || old.link.parent != brief.link.parent
                        || old.link.grant != brief.link.grant
                        || old.prompt != brief.prompt
                    {
                        return Err(missing());
                    }
                } else if self.line.iter().any(|e| e.id == id) {
                    return Err(missing());
                } else {
                    self.briefs.insert(id, brief);
                }
            }
            Action::Started(id, worker) => {
                if self.claimed.contains(&id)
                    && self.line.iter().any(|e| e.node == node && e.id == id)
                {
                    if let Some(b) = self.briefs.get_mut(&id) {
                        b.worker = Some(worker);
                    }
                    self.claimed.remove(&id);
                    self.line.retain(|e| e.id != id);
                }
            }
            Action::Filed(id, chair, seq) => {
                let b = self
                    .briefs
                    .get_mut(&id)
                    .filter(|b| b.link.chair == chair && b.worker.is_some())
                    .ok_or_else(missing)?;
                b.filed = Some(seq);
            }
            Action::Start {
                id,
                committee,
                actor,
                source,
            } => {
                let wake = matches!(source, Source::ManualWake | Source::Message);
                let person = matches!(source, Source::Person | Source::ManualWake);
                let retry = matches!(source, Source::Queued | Source::RemoteQueued);
                if self.cancelled.iter().any(|e| e.id == id) {
                    return Err(missing());
                }
                let found = self
                    .line
                    .iter()
                    .position(|e| e.id == id && (!wake || e.node == node));
                if let Some(i) = found {
                    let e = &self.line[i];
                    if e.actor != actor
                        || e.node != node
                        || e.committee != committee
                        || e.wake != wake
                    {
                        return Err(missing());
                    }
                } else if retry {
                    return Err(missing());
                }
                let link = if let Some(b) = self.briefs.get(&id) {
                    if b.committee != committee
                        || actor != Address::senator(&b.link.chair).in_text()
                        || b.worker.is_some()
                    {
                        return Err(missing());
                    }
                    Some(b.link.clone())
                } else {
                    None
                };
                let first = self.line.iter().position(|e| e.committee == committee);
                if !person && (!free(&committee) || first != found) {
                    if matches!(source, Source::Automatic) {
                        return Err(IpcError::bad_request(
                            "No worker place available / 暂无执行者名额",
                        ));
                    }
                    let i = found.unwrap_or_else(|| {
                        self.line.push(Entry {
                            id,
                            committee: committee.clone(),
                            actor,
                            node: node.into(),
                            wake,
                            queued_ms: now,
                            position: 0,
                            link,
                        });
                        self.line.len() - 1
                    });
                    let mut e = self.line[i].clone();
                    e.position = self.line[..=i]
                        .iter()
                        .filter(|e| e.committee == committee)
                        .count();
                    reply.waiting.push(e);
                } else {
                    if let Some(i) = found {
                        if wake {
                            self.line.remove(i);
                        } else {
                            reply.link = self.line[i].link.clone();
                            self.claimed.insert(id.clone());
                        }
                    }
                    if found.is_none() {
                        self.briefs.remove(&id);
                    }
                    if let Some(counts) = self.nodes.get_mut(node) {
                        *counts.entry(committee).or_default() += 1;
                    }
                }
            }
            Action::Inspect {
                committee,
                actor,
                cancel,
            } => {
                if let Some(id) = cancel {
                    let i = self
                        .line
                        .iter()
                        .position(|e| {
                            e.committee == committee && e.actor == actor && e.id == id && !e.wake
                        })
                        .ok_or_else(missing)?;
                    if self.claimed.contains(&id) {
                        return Err(missing());
                    }
                    self.cancelled.push(self.line.remove(i));
                }
                for e in self.line.iter().filter(|e| e.committee == committee) {
                    reply.waiting.push(Entry {
                        position: reply.waiting.len() + 1,
                        ..e.clone()
                    });
                }
                for (id, b) in &self.briefs {
                    if b.committee == committee
                        && Address::senator(&b.link.chair).in_text() == actor
                        && (b.worker.is_some() || reply.waiting.iter().any(|e| &e.id == id))
                    {
                        reply.briefs.insert(id.clone(), b.clone());
                    }
                }
                reply.unreported.clone_from(&self.unreported);
                for (name, counts) in &self.nodes {
                    if let Some(n) = counts.get(&committee) {
                        reply.held.insert(name.clone(), *n);
                    }
                }
            }
            Action::Poll => {
                reply
                    .waiting
                    .extend(self.cancelled.iter().filter(|e| e.node == node).cloned());
                let mut seen = BTreeSet::new();
                for e in &self.line {
                    if seen.insert(&e.committee)
                        && e.node == node
                        && (e.wake || self.claimed.contains(&e.id) || free(&e.committee))
                    {
                        reply.waiting.push(e.clone());
                    }
                }
            }
            Action::Remove(id) => {
                if self.line.iter().any(|e| e.node == node && e.id == id) {
                    self.claimed.remove(&id);
                }
                if self
                    .line
                    .iter()
                    .chain(&self.cancelled)
                    .any(|e| e.id == id && e.node == node)
                {
                    self.briefs.remove(&id);
                }
                self.line.retain(|e| e.node != node || e.id != id);
                self.cancelled.retain(|e| e.node != node || e.id != id);
            }
        }
        Ok(reply)
    }
}

impl Shared {
    pub(super) fn worker_exempt(&self, c: &CommitteeId, agent: &SenatorName) -> bool {
        self.chair_of(c).as_ref() == Some(agent)
            || self
                .office()
                .is_some_and(|o| o.agent_workers().any(|a| a == agent))
    }

    fn occupancy(&self) -> Result<Counts, IpcError> {
        // Sample permits first. Publication precedes release, so a concurrent
        // handoff can double count briefly but cannot open a place early.
        let mut counts = lock(&self.workers.starting).clone();
        let paths = Paths::new(&self.home);
        for (c, agent, id) in self.store.worker_hosts().map_err(internal)? {
            if !self.worker_exempt(&c, &agent)
                && crate::host::running(&paths, &id).map_err(IpcError::internal)?
            {
                *counts.entry(c).or_default() += 1;
            }
        }
        Ok(counts)
    }

    fn decide(
        &self,
        node: &str,
        report: Option<(Option<EventId>, Counts)>,
        action: Action,
    ) -> Result<Outcome, IpcError> {
        if matches!(
            action,
            Action::Start {
                source: Source::RemoteQueued,
                ..
            }
        ) && !crate::remote::agent_spawn_allowed(&Paths::new(&self.home), node)
        {
            return Err(IpcError::new(
                codes::NOT_A_PERSON,
                "Remote launch no longer allowed / 远程启动权限已撤回",
            ));
        }
        let mut guard = lock(&self.workers.ledger);
        if guard.is_none() {
            *guard = Some(
                self.store
                    .worker_queue()
                    .map_err(internal)?
                    .map(|s| serde_json::from_str(&s))
                    .transpose()
                    .map_err(IpcError::internal)?
                    .unwrap_or_default(),
            );
        }
        let current = guard.as_ref().expect("ledger loaded above");
        let mut next = current.clone();
        for retired in &self.config.retired_worker_nodes {
            next.nodes.remove(retired);
            next.versions.remove(retired);
            next.line.retain(|e| &e.node != retired);
            next.cancelled.retain(|e| &e.node != retired);
            next.claimed
                .retain(|id| next.line.iter().any(|e| &e.id == id));
            if retired == node && report.is_some() {
                return Err(IpcError::bad_request("Retired machine / 已停用的机器"));
            }
        }
        let remote = report.is_some();
        if let Some((previous, snapshot)) = report {
            if previous.as_ref() != current.versions.get(node) {
                return Ok(Outcome {
                    resync: true,
                    version: current.versions.get(node).cloned(),
                    ..Default::default()
                });
            }
            next.nodes.insert(node.into(), snapshot);
        }
        // Before its first report an already paired node might still
        // have live hosts from before the control plane was upgraded.
        if let Some(service) = self.remote.get() {
            next.unreported = service
                .node_devices()
                .into_iter()
                .map(|d| d.name)
                .filter(|n| {
                    !next.nodes.contains_key(n) && !self.config.retired_worker_nodes.contains(n)
                })
                .collect();
        }
        let start = match &action {
            Action::Start { committee, .. } => Some(committee.clone()),
            _ => None,
        };
        let local = if start.is_some() || !next.line.is_empty() {
            self.occupancy()?
        } else {
            Counts::new()
        };
        let mut reply = next.apply(
            node,
            action,
            &local,
            &self.config,
            chrono::Utc::now().timestamp_millis(),
        )?;
        if remote {
            if &next != current || (start.is_some() && reply.waiting.is_empty()) {
                next.versions.insert(node.into(), EventId::new());
            }
            reply.version = next.versions.get(node).cloned();
        }
        if &next != current {
            self.store
                .save_worker_queue(&serde_json::to_string(&next).map_err(IpcError::internal)?)
                .map_err(internal)?;
            *guard = Some(next);
        }
        if !remote
            && reply.waiting.is_empty()
            && let Some(c) = start
        {
            *lock(&self.workers.starting).entry(c).or_default() += 1;
        }
        Ok(reply)
    }

    pub(super) fn node_admission(&self, node: &str, operation: Value) -> Reply {
        wrap(
            serde_json::from_value(operation)
                .map_err(|e| IpcError::bad_request(e.to_string()))
                .and_then(|(report, action): ((Option<EventId>, Counts), Action)| {
                    self.decide(node, Some(report), action)
                }),
        )
    }

    async fn admission(&self, action: Action) -> Result<Outcome, IpcError> {
        let Some(hub) = self.workers.hub.get() else {
            return self.decide(self.machines.local(), None, action);
        };
        let mut version = self.workers.serial.lock().await;
        // A new daemon, or a lost response, can leave our last version
        // behind. A mismatch never applies the action. Resample once.
        let mut refreshed = false;
        let outcome = loop {
            let operation = serde_json::to_value(((&*version, self.occupancy()?), &action))
                .map_err(IpcError::internal)?;
            let reply = hub
                .call(&Request::WorkerAdmission { operation }, true)
                .await;
            if let Some(error) = reply.error {
                return Err(error);
            }
            let outcome: Outcome = serde_json::from_value(reply.result.unwrap_or_default())
                .map_err(IpcError::internal)?;
            version.clone_from(&outcome.version);
            if !outcome.resync {
                break outcome;
            }
            if refreshed {
                return Err(IpcError::new(
                    codes::SERVER,
                    "Worker count changed / 执行者数量已变更",
                ));
            }
            refreshed = true;
        };
        if outcome.waiting.is_empty()
            && let Action::Start { committee, .. } = action
        {
            *lock(&self.workers.starting).entry(committee).or_default() += 1;
        }
        Ok(outcome)
    }

    pub(super) async fn reserve_worker(
        &self,
        c: &CommitteeId,
        id: &str,
        actor: String,
        source: Source,
    ) -> Result<Permit<'_>, IpcError> {
        let outcome = self
            .admission(Action::Start {
                id: id.into(),
                committee: c.clone(),
                actor,
                source,
            })
            .await?;
        if let Some(entry) = outcome.waiting.first() {
            let mut value = serde_json::to_value(entry).map_err(IpcError::internal)?;
            value["state"] = Value::String("waiting".into());
            value["message"] = Value::String(self.locale.pick(
                format!("正在排队，第 {} 位。", entry.position),
                format!("Waiting in position {}.", entry.position),
            ));
            return Err(IpcError::new("worker_waiting", value.to_string()));
        }
        Ok(Permit(&self.workers, c.clone(), outcome.link))
    }

    pub(super) async fn stage_worker(
        &self,
        session: &SessionSelector,
        standing: &ipc::DelegationStanding,
        id: String,
        prompt: String,
    ) -> Result<(), IpcError> {
        let uuid = uuid::Uuid::parse_str(&id).map_err(IpcError::internal)?;
        if uuid.get_version() != Some(uuid::Version::SortRand) || prompt.trim().is_empty() {
            return Err(IpcError::bad_request("Invalid delegated launch"));
        }
        let chair = self.delegating_chair(session, &standing.committee)?;
        let expires = chrono::Utc::now().timestamp_millis() + 7 * 86_400_000;
        let brief = Brief {
            committee: standing.committee.clone(),
            link: Link {
                chair,
                parent: standing.parent,
                grant: standing.grant,
                notice: EventId::new(),
            },
            prompt,
            worker: None,
            filed: None,
            expires,
        };
        self.admission(Action::Stage(uuid.to_string(), brief))
            .await?;
        Ok(())
    }

    pub(super) async fn worker_started(
        &self,
        id: String,
        worker: SenatorName,
    ) -> Result<(), IpcError> {
        self.admission(Action::Started(id, worker)).await?;
        Ok(())
    }

    pub(super) async fn worker_queue(
        &self,
        session: &SessionSelector,
        committee: Option<CommitteeId>,
        cancel: Option<String>,
        file: Option<String>,
    ) -> Result<Value, IpcError> {
        if file.is_some() && cancel.is_some() {
            return Err(IpcError::bad_request("Choose file or cancel"));
        }
        let committee = match committee {
            Some(c) => c,
            None => self.bound(&self.resolve(session)?)?,
        };
        let auth = self.authorize_spawn(session, None).await?;
        auth.check_target(&committee, false)?;
        let mut outcome = self
            .admission(Action::Inspect {
                committee: committee.clone(),
                actor: auth.actor(),
                cancel,
            })
            .await?;
        if let Some(id) = file {
            let b = outcome
                .briefs
                .get(&id)
                .ok_or_else(|| IpcError::bad_request("No saved task / 未找到任务"))?;
            let worker = b
                .worker
                .clone()
                .ok_or_else(|| IpcError::bad_request("Still waiting / 仍在排队"))?;
            let command = EventId::from_bytes(
                *uuid::Uuid::parse_str(&id)
                    .map_err(IpcError::internal)?
                    .as_bytes(),
            );
            let posted = self
                .on_thread_mutate(
                    session,
                    committee,
                    b.link.parent,
                    command,
                    api::ThreadOperation::Delegate {
                        worker,
                        body: b.prompt.clone(),
                    },
                )
                .await?;
            self.admission(Action::Filed(id, b.link.chair.clone(), posted.seq))
                .await?;
            return serde_json::to_value(posted).map_err(IpcError::internal);
        }
        // The original spawn retry can file the same command directly.
        // Reconcile lost filing receipts against the server's usage log.
        for (id, b) in &mut outcome.briefs {
            if b.worker.is_some()
                && b.filed.is_none()
                && let Ok(uuid) = uuid::Uuid::parse_str(id)
                && let Ok(grant) = self.fetch_event(&committee, b.link.grant).await
                && let Ok(Some(child)) = self
                    .delegated_child(&committee, &grant, &EventId::from_bytes(*uuid.as_bytes()))
                    .await
            {
                b.filed = Some(child.seq);
                self.admission(Action::Filed(id.clone(), b.link.chair.clone(), child.seq))
                    .await?;
            }
        }
        let mut value = serde_json::to_value(&outcome).map_err(IpcError::internal)?;
        for (id, b) in outcome.briefs {
            if b.worker.is_some() && b.filed.is_none() {
                value["briefs"][&id]["status"] = serde_json::json!(
                    self.locale
                        .pick("已启动，任务尚未提交", "started, task not filed")
                );
            }
        }
        Ok(value)
    }

    pub(super) async fn remove_waiter(&self, id: String) -> Result<(), IpcError> {
        self.admission(Action::Remove(id)).await.map(|_| ())
    }
}

impl Shared {
    pub(super) async fn reserve_restore(
        &self,
        selector: &SessionSelector,
        auth: &host_policy::HostAuthority,
        session: &Session,
        committee: &CommitteeId,
        model: &ipc::HostedModel,
        cause: RestoreCause<'_>,
    ) -> Result<Permit<'_>, IpcError> {
        if matches!(cause, RestoreCause::AutoResume) {
            return self
                .reserve_worker(
                    committee,
                    &ipc::new_spawn_attempt_id(),
                    auth.actor(),
                    Source::Automatic,
                )
                .await;
        }
        let retry = if let RestoreCause::Queued(saved) = cause {
            Some(saved)
        } else {
            None
        };
        if let Some(saved) = retry
            && (saved.term != auth.term
                || session.session_id != saved.session
                || session.incarnation != saved.incarnation)
        {
            return Err(IpcError::bad_request(
                "Restore target or chair changed / 恢复目标或主席已变更",
            ));
        }
        let person = *selector == SessionSelector::default() && retry.is_none();
        let id = retry.map_or_else(|| format!("restore-{}", EventId::new()), |r| r.id.clone());
        if !person && retry.is_none() {
            let intent = Restore {
                id: id.clone(),
                selector: selector.clone(),
                term: auth.term.clone(),
                agent: session.agent.clone(),
                session: session.session_id.clone(),
                incarnation: session.incarnation,
                model: model.clone(),
            };
            let record = serde_json::to_string(&intent).map_err(IpcError::internal)?;
            self.store
                .insert_spawn_attempt(
                    &id,
                    &record,
                    chrono::Utc::now().timestamp_millis() + 7 * 86_400_000,
                )
                .map_err(internal)?;
        }
        let permit = self
            .reserve_worker(
                committee,
                &id,
                auth.actor(),
                if person {
                    Source::Person
                } else if retry.is_some() {
                    Source::Queued
                } else {
                    Source::Agent
                },
            )
            .await?;
        if let Some(intent) = retry {
            let record = serde_json::to_string(intent).map_err(IpcError::internal)?;
            if !self
                .store
                .advance_spawn_attempt(&id, &record, "null")
                .map_err(internal)?
            {
                return Err(IpcError::bad_request(
                    "Restore already claimed / 恢复请求已处理",
                ));
            }
        }
        Ok(permit)
    }

    async fn retry_restore(&self, entry: Entry) -> Result<(), IpcError> {
        let saved = self.store.spawn_attempt(&entry.id).map_err(internal)?;
        if let Some(intent) = saved.and_then(|s| serde_json::from_str::<Restore>(&s).ok()) {
            let name = AliasName::bare(intent.agent.clone());
            let result = self
                .restore_inner(
                    &intent.selector,
                    &name,
                    intent.model.clone(),
                    None,
                    RestoreCause::Queued(&intent),
                )
                .await;
            if let Err(error) = result {
                if matches!(
                    error.code.as_str(),
                    "worker_waiting" | codes::MACHINE_OFFLINE | codes::SERVER
                ) {
                    return Ok(());
                }
                let note = NewEvent::new(
                    entry.committee,
                    Kind::Note,
                    self.person(),
                    self.locale.pick(
                        format!("恢复 {} 失败。{}", intent.agent, error.message),
                        format!("Could not restore {}. {}", intent.agent, error.message),
                    ),
                );
                self.store.queue_host_notice(&note).map_err(internal)?;
            }
        }
        self.remove_waiter(entry.id).await
    }

    pub(super) async fn drain_workers(&self) -> Result<(), IpcError> {
        for entry in self.admission(Action::Poll).await?.waiting {
            if entry.wake {
                let still_waiting = if let Some(sid) = entry.id.strip_prefix("wake-")
                    && let Some(s) = self.store.session(sid).map_err(internal)?
                {
                    self.store.sleeping_phase(sid).map_err(internal)?
                        == Some(ipc::Hibernation::Hibernated)
                        && !self.worker_exempt(&entry.committee, &s.agent)
                        && self
                            .store
                            .pending_for(&s.agent, &entry.committee)
                            .map_err(internal)?
                            .iter()
                            .any(|item| {
                                delivery::wake_item(&item.event, &item.agent, &self.people())
                                    && matches!(self.route(item, &[&s]), Ok(Route::To(_)))
                            })
                } else {
                    false
                };
                if !still_waiting {
                    self.remove_waiter(entry.id).await?;
                }
                self.work.notify_one();
            } else if entry.id.starts_with("restore-") {
                on_heap(|| self.retry_restore(entry)).await?;
            } else {
                on_heap(|| self.retry_worker(entry)).await;
            }
        }
        Ok(())
    }
}

pub(super) async fn schedule(shared: Arc<Shared>, mut shutdown: watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _=shutdown.changed()=>return,
            _=tick.tick()=>{}
        }
        if let Err(error) = shared.drain_workers().await {
            tracing::debug!(%error,"worker queue unavailable");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn worker_limit_pause_in_progress_still_counts() -> anyhow::Result<()> {
        use crate::state::{HostedRegistration, SessionUpsert};
        let dir = tempfile::tempdir()?;
        let front = machines::tests::test_front_with(dir.path(), "studio", None).await;
        let shared = front.primary();
        let c: CommitteeId = "west".parse()?;
        let mut hosts = Vec::new();
        for i in 0..8 {
            let id = EventId::new();
            let path = crate::host::directory(&Paths::new(dir.path()), &id);
            std::fs::create_dir_all(&path)?;
            crate::fsmode::set_mode(path.parent().unwrap(), 0o700)?;
            crate::fsmode::set_mode(&path, 0o700)?;
            let owner = std::fs::File::create_new(path.join("owner"))?;
            owner.lock()?;
            let s = shared.store.register_hosted_session(
                &SessionUpsert {
                    session_id: format!("worker-{i}"),
                    cwd: dir.path().into(),
                    git_root: None,
                    branch: None,
                    inferred_committee: None,
                    socket: None,
                    token: None,
                    claude_pid: None,
                    transcript_path: None,
                    ancestor_pids: vec![],
                    runtime: Runtime::Claude,
                    agent: format!("claude-worker-{i}").parse()?,
                    agent_source: AgentSource::Harness,
                },
                &id,
                &c,
                HostedRegistration {
                    cursor: None,
                    model: &Default::default(),
                    review_mode: None,
                    private_codex: false,
                    project: Default::default(),
                },
            )?;
            hosts.push((owner, id, s));
        }
        assert_eq!(shared.occupancy()?[&c], 8);
        let agent = &hosts[0].2.agent;
        shared
            .store
            .mark_paused(agent, &c, chrono::Utc::now(), None)?;
        let ninth = shared
            .reserve_worker(&c, "ninth", "lead".into(), Source::Agent)
            .await;
        // stop_audited failed while the owner lock remained held.
        shared.store.clear_paused(agent)?;
        assert_eq!(shared.occupancy()?[&c], 8);
        assert!(matches!(ninth, Err(e) if e.code == "worker_waiting"));
        Ok(())
    }

    #[tokio::test]
    async fn worker_limit_poll_during_launch_preserves_delegated_brief() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let front = machines::tests::test_front_with(dir.path(), "studio", None).await;
        let s = front.primary();
        let c: CommitteeId = "west".parse()?;
        let id = ipc::new_spawn_attempt_id();
        let chair: SenatorName = "lead".parse()?;
        let actor = Address::senator(&chair).in_text();
        let brief = Brief {
            committee: c.clone(),
            link: Link {
                chair,
                parent: Seq(1),
                grant: Seq(2),
                notice: EventId::new(),
            },
            prompt: "test".into(),
            worker: None,
            filed: None,
            expires: i64::MAX,
        };
        let mut held = vec![];
        for i in 0..8 {
            held.push(
                s.reserve_worker(&c, &i.to_string(), actor.clone(), Source::Agent)
                    .await?,
            );
        }
        s.admission(Action::Stage(id.clone(), brief)).await?;
        assert!(
            matches!(s.reserve_worker(&c, &id, actor.clone(), Source::Agent).await,
            Err(e) if e.code == "worker_waiting")
        );
        drop(held);
        // Freeze a caller retry between begin_launch and record_created.
        let guard = s.spawn_attempts.lock().await;
        let _permit = s
            .reserve_worker(&c, &id, actor.clone(), Source::Queued)
            .await?;
        let order = s.resolve_spawn_order(host_policy::SpawnInput {
            runtime: Some(ipc::HostedRuntime::Claude),
            profile: None,
            committee: c.clone(),
            alias: None,
            duty: None,
            cwd: dir.path().to_owned().into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
        })?;
        let record = serde_json::json!({"phase":"Launching","actor":actor,"order":order});
        assert!(
            s.store
                .insert_spawn_attempt(&id, &record.to_string(), i64::MAX)?
        );
        let mut poll = Box::pin(s.drain_workers());
        if let std::task::Poll::Ready(result) = futures::poll!(&mut poll) {
            result?;
        }
        drop(poll);
        let worker: SenatorName = "worker".parse()?;
        s.worker_started(id.clone(), worker.clone()).await?;
        drop(guard);
        let list = s
            .admission(Action::Inspect {
                committee: c,
                actor,
                cancel: None,
            })
            .await?;
        assert_eq!(
            list.briefs.get(&id).and_then(|b| b.worker.as_ref()),
            Some(&worker)
        );
        Ok(())
    }

    fn start(id: &str, wake: bool, person: bool, retry: bool) -> Action {
        Action::Start {
            id: id.into(),
            committee: "west".parse().unwrap(),
            actor: "chair".into(),
            source: if person {
                Source::Person
            } else if wake {
                Source::Message
            } else if retry {
                Source::Queued
            } else {
                Source::Agent
            },
        }
    }

    #[test]
    fn worker_limit_mixed_wakes_and_starts_keep_arrival_order() -> anyhow::Result<()> {
        let mut config = BridgeConfig::new("http://127.0.0.1", "test", "alice".parse()?);
        let committee: CommitteeId = "west".parse()?;
        config.worker_limits.insert("west".into(), 1.try_into()?);
        let full = Counts::from([(committee.clone(), 1)]);
        let empty = Counts::new();
        let mut q = Ledger::default();
        let order = [
            ("first", false),
            ("mail", true),
            ("third", false),
            ("later", true),
        ];
        for (index, (id, wake)) in order.iter().enumerate() {
            let held = q.apply("local", start(id, *wake, false, false), &full, &config, 1)?;
            assert_eq!(held.waiting[0].position, index + 1);
        }
        let person = q.apply(
            "local",
            start("person", false, true, false),
            &full,
            &config,
            2,
        )?;
        assert!(person.waiting.is_empty());
        let over = Counts::from([(committee, 2)]);
        assert_eq!(
            q.apply(
                "local",
                start("first", false, false, true),
                &over,
                &config,
                3
            )?
            .waiting[0]
                .queued_ms,
            1
        );
        for (id, wake) in order {
            let poll = q.apply("local", Action::Poll, &empty, &config, 4)?;
            assert_eq!(poll.waiting[0].id, id);
            let go = q.apply("local", start(id, wake, false, true), &empty, &config, 5)?;
            assert!(go.waiting.is_empty());
            q.apply("local", Action::Remove(id.into()), &empty, &config, 5)?;
        }
        assert!(q.line.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn worker_limit_failed_launch_releases_and_cancel_is_final() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let front = machines::tests::test_front_with(dir.path(), "studio", None).await;
        let s = front.primary();
        let c: CommitteeId = "west".parse()?;
        let mut permits = Vec::new();
        for i in 0..8 {
            permits.push(
                s.reserve_worker(&c, &i.to_string(), "chair".into(), Source::Agent)
                    .await?,
            );
        }
        let waiting = s.admission(start("held", false, false, false)).await?;
        assert_eq!(waiting.waiting[0].position, 1);
        let cancel = |actor: &str| Action::Inspect {
            committee: c.clone(),
            actor: actor.into(),
            cancel: Some("held".into()),
        };
        assert!(s.admission(cancel("other")).await.is_err());
        assert!(s.admission(cancel("chair")).await?.waiting.is_empty());
        drop(permits.pop());
        assert!(
            s.admission(start("held", false, false, true))
                .await
                .is_err()
        );
        let next = s
            .reserve_worker(&c, "new", "chair".into(), Source::Agent)
            .await?;
        drop(next);
        assert_eq!(s.occupancy()?[&c], 7);
        Ok(())
    }

    #[tokio::test]
    async fn worker_limit_delayed_node_report_cannot_release_a_new_grant() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let c: CommitteeId = "west".parse()?;
        let front = machines::tests::test_front_with(dir.path(), "studio", None).await;
        let granted = front.primary().decide(
            "east",
            Some((None, Counts::new())),
            start("job", false, false, false),
        )?;
        assert!(granted.version.is_some());
        drop(front);
        let front = machines::tests::test_front_with(dir.path(), "studio", None).await;
        let s = front.primary();
        let stale = s.decide("east", Some((None, Counts::new())), Action::Poll)?;
        assert!(stale.resync);
        assert_eq!(stale.version, granted.version);
        let list = || Action::Inspect {
            committee: c.clone(),
            actor: "lead".into(),
            cancel: None,
        };
        assert_eq!(s.admission(list()).await?.held["east"], 1);
        drop(front);
        let retired =
            machines::tests::test_front_configured(dir.path(), "studio", None, |_, cfg| {
                cfg.retired_worker_nodes.push("east".into())
            })
            .await;
        assert!(retired.primary().admission(list()).await?.held.is_empty());
        assert!(
            retired
                .primary()
                .decide("east", Some((granted.version, Counts::new())), Action::Poll)
                .is_err()
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn worker_limit_twenty_local_starts_share_one_reservation_boundary() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let front = machines::tests::test_front_with(dir.path(), "studio", None).await;
        let ready = Arc::new(tokio::sync::Barrier::new(20));
        let admitted = Arc::new(tokio::sync::Barrier::new(20));
        let mut jobs = tokio::task::JoinSet::new();
        for i in 0..20 {
            let shared = front.primary().clone();
            let ready = ready.clone();
            let admitted = admitted.clone();
            jobs.spawn(async move {
                let c = "west".parse().unwrap();
                ready.wait().await;
                let result = shared
                    .reserve_worker(&c, &i.to_string(), "lead".into(), Source::Agent)
                    .await;
                admitted.wait().await;
                if let Err(error) = result {
                    assert_eq!(error.code, "worker_waiting");
                    false
                } else {
                    true
                }
            });
        }
        let mut n = 0;
        while let Some(job) = jobs.join_next().await {
            n += usize::from(job?);
        }
        assert_eq!(n, 8);
        Ok(())
    }

    #[test]
    fn worker_limit_config_rejects_zero() {
        let config = BridgeConfig::new("http://127.0.0.1", "test", "alice".parse().unwrap());
        let text = toml::to_string(&config).unwrap();
        assert!(
            toml::from_str::<BridgeConfig>(&format!("{text}\n[worker_limits]\nwest=0")).is_err()
        );
        let valid: BridgeConfig =
            toml::from_str(&format!("{text}\n[worker_limits]\nwest=2")).unwrap();
        assert_eq!(valid.worker_limits["west"].get(), 2);
    }
}
