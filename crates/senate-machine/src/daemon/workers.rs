//! The control plane serializes decisions. A node serializes reports with
//! acquiring its next permit. A report replaces only that node's previous
//! occupancy, including any permits it still holds across launch_host.
use super::*;
use serde::Deserialize;
use serde_json::Value;

type Counts = BTreeMap<CommitteeId, usize>;

#[derive(Default)]
pub(super) struct Workers {
    pub(super) hub: std::sync::OnceLock<Arc<node_mode::HubLink>>,
    serial: tokio::sync::Mutex<()>,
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
        wake: bool,
        person: bool,
        retry: bool,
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
    waiting: Vec<Entry>,
    held: BTreeMap<String, usize>,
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
            count(committee)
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
                wake,
                person,
                retry,
            } => {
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
        report: Option<Counts>,
        action: Action,
    ) -> Result<Outcome, IpcError> {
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
            next.line.retain(|e| &e.node != retired);
            next.cancelled.retain(|e| &e.node != retired);
            next.claimed
                .retain(|id| next.line.iter().any(|e| &e.id == id));
            if retired == node && report.is_some() {
                return Err(IpcError::bad_request("Retired machine / 已停用的机器"));
            }
        }
        let remote = report.is_some();
        if let Some(snapshot) = report {
            next.nodes.insert(node.into(), snapshot);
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
        let reply = next.apply(
            node,
            action,
            &local,
            &self.config,
            chrono::Utc::now().timestamp_millis(),
        )?;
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
                .and_then(|(report, action): (Counts, Action)| {
                    self.decide(node, Some(report), action)
                }),
        )
    }

    async fn admission(&self, action: Action) -> Result<Outcome, IpcError> {
        let Some(hub) = self.workers.hub.get() else {
            return self.decide(self.machines.local(), None, action);
        };
        let _guard = self.workers.serial.lock().await;
        let operation =
            serde_json::to_value((self.occupancy()?, &action)).map_err(IpcError::internal)?;
        let reply = hub
            .call(&Request::WorkerAdmission { operation }, true)
            .await;
        if let Some(error) = reply.error {
            return Err(error);
        }
        let outcome: Outcome =
            serde_json::from_value(reply.result.unwrap_or_default()).map_err(IpcError::internal)?;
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
        wake: bool,
        person: bool,
        retry: bool,
    ) -> Result<Permit<'_>, IpcError> {
        let outcome = self
            .admission(Action::Start {
                id: id.into(),
                committee: c.clone(),
                actor,
                wake,
                person,
                retry,
            })
            .await?;
        if let Some(entry) = outcome.waiting.first() {
            let mut value = serde_json::to_value(entry).map_err(IpcError::internal)?;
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
        let outcome = self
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

    fn start(id: &str, wake: bool, person: bool, retry: bool) -> Action {
        Action::Start {
            id: id.into(),
            committee: "west".parse().unwrap(),
            actor: "chair".into(),
            wake,
            person,
            retry,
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
                s.reserve_worker(&c, &i.to_string(), "chair".into(), false, false, false)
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
            .reserve_worker(&c, "new", "chair".into(), false, false, false)
            .await?;
        drop(next);
        assert_eq!(s.occupancy()?[&c], 7);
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
