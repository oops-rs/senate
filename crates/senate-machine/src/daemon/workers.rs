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
    AutoResume(i64),
    Queued(&'a Restore),
}

impl RestoreCause<'_> {
    pub(super) fn automatic_pause(self) -> Option<i64> {
        match self {
            Self::AutoResume(at) => Some(at),
            Self::Queued(saved) => saved.automatic_pause,
            Self::Direct => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Restore {
    id: String,
    selector: SessionSelector,
    term: host_policy::ChairTerm,
    agent: SenatorName,
    session: String,
    incarnation: u64,
    model: ipc::HostedModel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    automatic_pause: Option<i64>,
}

#[derive(Default)]
pub(super) struct Workers {
    #[cfg(test)]
    pub(super) legacy_fixture: std::sync::atomic::AtomicBool,
    pub(super) hub: std::sync::OnceLock<Arc<node_mode::HubLink>>,
    serial: tokio::sync::Mutex<Connection>,
    // Only pauses observed during startup are eligible on reconnect.
    deferred: Mutex<BTreeMap<SenatorName, crate::state::Paused>>,
    starting: Mutex<Counts>,
    ledger: Mutex<Option<Ledger>>,
}

#[derive(Default)]
struct Connection {
    version: Option<EventId>,
    supported: bool,
}

impl Workers {
    pub(super) fn defer_resume(&self, pause: &crate::state::Paused) {
        lock(&self.deferred).insert(pause.agent.clone(), pause.clone());
    }

    pub(super) async fn reconnect(&self) {
        // Serialize with in-flight probes so a late answer from the old
        // tunnel cannot set the capability for its successor.
        *self.serial.lock().await = Connection::default();
    }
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
    prompt: Arc<str>,
    #[serde(default)]
    origin: String,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    unknown: bool,
    worker: Option<SenatorName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_session: Option<String>,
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

impl Entry {
    /// The senator who asked, from the actor's text form.
    pub(super) fn asker(&self) -> Option<SenatorName> {
        self.actor
            .strip_prefix("[senator::")?
            .strip_suffix(']')?
            .parse()
            .ok()
    }
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct Ledger {
    #[serde(skip)]
    offline: BTreeSet<String>,
    // Every name in this snapshot refers to this particular pairing.
    // Compare before accepting a new report, even across a daemon restart.
    #[serde(default)]
    devices: BTreeMap<String, String>,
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
    Retired(String),
    Finished(String, Option<(SenatorName, String)>),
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
    Missing(String),
    Remove(String),
}

#[derive(Default, Serialize, Deserialize)]
struct Outcome {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<EventId>,
    #[serde(default)]
    resync: bool,
    waiting: Vec<Entry>,
    #[serde(default)]
    node_status: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    unfiled: BTreeMap<String, (SenatorName, Option<String>)>,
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
            count(committee)
                < config
                    .worker_limits
                    .get(committee.as_str())
                    .map_or(8, |v| v.get())
        };
        let missing = || IpcError::bad_request("No matching waiting worker / 没有相符的排队任务");
        self.briefs.retain(|id, b| {
            (b.filed.is_none() && (b.worker.is_some() || b.unknown))
                || b.expires > now
                || self.line.iter().any(|e| &e.id == id)
        });
        let action = match action {
            Action::Missing(id) if self.claimed.contains(&id) => Action::Finished(id, None),
            other => other,
        };
        match action {
            Action::Stage(id, mut brief) => {
                brief.origin = node.into();
                brief.target = None;
                brief.worker_session = None;
                brief.unknown = false;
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
            Action::Retired(id) => {
                if self.briefs.get(&id).is_some_and(|b| {
                    b.target.as_deref() == Some(node) && b.worker.is_some() && b.filed.is_none()
                }) {
                    self.briefs.remove(&id);
                }
            }
            Action::Finished(id, worker) => {
                if self.claimed.contains(&id)
                    && self.line.iter().any(|e| e.node == node && e.id == id)
                {
                    if let Some(b) = self.briefs.get_mut(&id) {
                        b.unknown = worker.is_none();
                        if let Some((name, session)) = worker {
                            b.worker = Some(name);
                            b.worker_session = Some(session);
                        }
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
                let link = if let Some(b) = self.briefs.get_mut(&id) {
                    if b.committee != committee
                        || actor != Address::senator(&b.link.chair).in_text()
                        || b.worker.is_some()
                        || b.unknown
                    {
                        return Err(missing());
                    }
                    b.target = Some(node.into());
                    Some(b.link.clone())
                } else {
                    None
                };
                let first = self
                    .line
                    .iter()
                    .position(|e| e.committee == committee && !self.offline.contains(&e.node));
                if !person && (!free(&committee) || first != found) {
                    if matches!(source, Source::Automatic) {
                        return Err(IpcError::bad_request(
                            "All worker places are taken / 执行者名额已满",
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
                        && (b.unknown
                            || b.worker.is_some()
                            || reply.waiting.iter().any(|e| &e.id == id))
                    {
                        reply.briefs.insert(id.clone(), b.clone());
                    }
                }
                reply.unreported.clone_from(&self.unreported);
            }
            Action::Poll => {
                reply
                    .waiting
                    .extend(self.cancelled.iter().filter(|e| e.node == node).cloned());
                let mut seen = BTreeSet::new();
                for e in &self.line {
                    if !self.offline.contains(&e.node)
                        && seen.insert(&e.committee)
                        && e.node == node
                        && (e.wake || self.claimed.contains(&e.id) || free(&e.committee))
                    {
                        reply.waiting.push(e.clone());
                    }
                }
            }
            Action::Missing(id) | Action::Remove(id) => {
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

// Only a successful authenticated Machines reply can establish legacy
// operation. A failed RPC never downgrades an upgraded control plane.
fn worker_support(reply: Reply) -> Result<bool, IpcError> {
    if let Some(error) = reply.error {
        return Err(error);
    }
    let mut value = reply.result.unwrap_or_default();
    let support = value
        .as_object_mut()
        .and_then(|m| m.remove("worker_admission"));
    let _: ipc::MachinesReply = serde_json::from_value(value).map_err(IpcError::internal)?;
    match support {
        Some(Value::Bool(supported)) => Ok(supported),
        None => Ok(false),
        _ => Err(IpcError::bad_request(
            "Invalid worker capability / 执行者限额协议无效",
        )),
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
        report: Option<(&str, Option<EventId>, Counts)>,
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
        let remote = report.is_some();
        let local_name = self.machines.local();
        // Before the pairing service is published the persisted counts
        // still apply. Absence of a service is not evidence of revocation.
        let paired = self.remote.get().map(|service| {
            service
                .node_devices()
                .into_iter()
                .map(|d| (d.name, d.id))
                .collect::<BTreeMap<_, _>>()
        });
        let valid = |name: &str| {
            name == local_name
                || paired.as_ref().is_none_or(|devices| {
                    devices
                        .get(name)
                        .is_some_and(|id| current.devices.get(name).is_none_or(|old| old == id))
                })
        };
        if let Some((device, previous, _)) = &report {
            if paired
                .as_ref()
                .is_some_and(|devices| devices.get(node).map(String::as_str) != Some(*device))
            {
                return Err(IpcError::bad_request(
                    "Machine no longer paired / 机器已取消配对",
                ));
            }
            let expected = current.versions.get(node).filter(|_| valid(node));
            if previous.as_ref() != expected {
                return Ok(Outcome {
                    resync: true,
                    version: expected.cloned(),
                    ..Default::default()
                });
            }
        }
        let brief_valid = |b: &Brief| {
            (b.origin.is_empty() || valid(&b.origin)) && b.target.as_deref().is_none_or(valid)
        };
        let mut unfiled = BTreeMap::new();
        if matches!(action, Action::Poll) {
            for (id, b) in &current.briefs {
                if b.target.as_deref() == Some(node)
                    && b.filed.is_none()
                    && brief_valid(b)
                    && let Some(worker) = &b.worker
                {
                    unfiled.insert(id.clone(), (worker.clone(), b.worker_session.clone()));
                }
            }
        }
        if matches!(action, Action::Poll)
            && current.line.is_empty()
            && current.cancelled.is_empty()
            && report
                .as_ref()
                .is_none_or(|(_, _, counts)| current.nodes.get(node) == Some(counts))
            && paired
                .as_ref()
                .is_none_or(|devices| devices == &current.devices)
            && current.nodes.keys().all(|name| valid(name))
            && current.briefs.values().all(brief_valid)
        {
            return Ok(Outcome {
                unfiled,
                version: current.versions.get(node).cloned(),
                ..Default::default()
            });
        }
        let mut next = current.clone();
        if let Some(devices) = &paired {
            next.devices.clone_from(devices);
            next.nodes.retain(|n, _| valid(n));
            next.versions.retain(|n, _| valid(n));
            next.line
                .retain(|e| valid(&e.node) && next.briefs.get(&e.id).is_none_or(brief_valid));
            next.cancelled
                .retain(|e| valid(&e.node) && next.briefs.get(&e.id).is_none_or(brief_valid));
            next.claimed
                .retain(|id| next.line.iter().any(|e| &e.id == id));
            next.briefs.retain(|_, b| brief_valid(b));
        }
        if let Some((device, _, snapshot)) = report {
            next.devices.insert(node.into(), device.into());
            next.nodes.insert(node.into(), snapshot);
        }
        next.unreported = next
            .devices
            .keys()
            .filter(|n| !next.nodes.contains_key(*n))
            .cloned()
            .collect();
        let online = if next.line.is_empty() {
            Vec::new()
        } else {
            self.machines.online_names()
        };
        next.offline = next
            .line
            .iter()
            .filter(|e| e.node != local_name && e.node != node && !online.contains(&e.node))
            .map(|e| e.node.clone())
            .collect();
        let start = match &action {
            Action::Start { committee, .. } => Some(committee.clone()),
            _ => None,
        };
        let inspect = match &action {
            Action::Inspect { committee, .. } => Some(committee.clone()),
            _ => None,
        };
        let mut local = if start.is_some() || inspect.is_some() || !next.line.is_empty() {
            self.occupancy()?
        } else {
            Counts::new()
        };
        let mut held = BTreeMap::new();
        let committee = start.as_ref().or(inspect.as_ref());
        if let Some(c) = committee
            && let Some(&n) = local.get(c)
            && n > 0
        {
            held.insert(local_name.to_string(), n);
        }
        if !next.unreported.is_empty() {
            for row in self.machines.sessions().0 {
                if let (Some(name), Some(c)) = (row.machine, row.committee)
                    && next.unreported.contains(&name)
                    && self.machines.connected_device(&name, &next.devices[&name])
                    && row.state == ipc::HostState::Running
                    && !row.chair
                    && !self.worker_exempt(&c, &row.primary)
                {
                    if Some(&c) == committee {
                        *held.entry(name).or_default() += 1;
                    }
                    *local.entry(c).or_default() += 1;
                }
            }
        }
        let mut reply = next.apply(
            node,
            action,
            &local,
            &self.config,
            chrono::Utc::now().timestamp_millis(),
        )?;
        if (inspect.is_some() || !reply.waiting.is_empty())
            && let Some(c) = committee
        {
            for (name, counts) in &next.nodes {
                if let Some(&n) = counts.get(c)
                    && n > 0
                {
                    held.insert(name.clone(), n);
                }
            }
            reply.held = held;
            let older = self.machines.older_worker_nodes();
            for name in next.unreported.iter().chain(older.iter()) {
                reply.node_status.insert(
                    name.clone(),
                    if older.contains(name) {
                        self.locale
                            .pick("旧版本，未限制", "older version, not limited")
                    } else {
                        self.locale.pick("尚未上报", "not reported")
                    }
                    .into(),
                );
            }
        }
        reply.unfiled = unfiled;
        next.offline.clear();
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

    pub(super) fn node_admission(&self, node: &str, device_id: &str, operation: Value) -> Reply {
        wrap(
            serde_json::from_value(operation)
                .map_err(|e| IpcError::bad_request(e.to_string()))
                .and_then(|(report, action): ((Option<EventId>, Counts), Action)| {
                    self.decide(node, Some((device_id, report.0, report.1)), action)
                }),
        )
    }

    async fn admission(&self, action: Action) -> Result<Outcome, IpcError> {
        let Some(hub) = self.workers.hub.get() else {
            return self.decide(self.machines.local(), None, action);
        };
        let personal = matches!(
            action,
            Action::Start {
                source: Source::Person | Source::ManualWake,
                ..
            }
        );
        let result = async {
            let mut connection = self.workers.serial.lock().await;
            let outcome = self.remote_admission(hub, &mut connection, &action).await?;
            if outcome.waiting.is_empty()
                && let Action::Start { committee, .. } = &action
            {
                *lock(&self.workers.starting)
                    .entry(committee.clone())
                    .or_default() += 1;
            }
            Ok(outcome)
        };
        if !personal {
            return result.await;
        }
        // A lost grant is reconciled by the next versioned report.
        if let Ok(Ok(outcome)) = tokio::time::timeout(Duration::from_secs(2), result).await {
            return Ok(outcome);
        }
        if let Action::Start { committee, .. } = action {
            *lock(&self.workers.starting).entry(committee).or_default() += 1;
        }
        Ok(Outcome::default())
    }

    async fn remote_admission(
        &self,
        hub: &node_mode::HubLink,
        connection: &mut Connection,
        action: &Action,
    ) -> Result<Outcome, IpcError> {
        if !connection.supported {
            let reply = hub.call(&Request::Machines, true).await;
            if worker_support(reply)? {
                connection.supported = true;
            } else {
                return match action {
                    Action::Start {
                        source:
                            Source::Agent
                            | Source::Message
                            | Source::Person
                            | Source::ManualWake
                            | Source::Automatic,
                        ..
                    }
                    | Action::Stage(..)
                    | Action::Poll => Ok(Outcome::default()),
                    _ => Err(IpcError::bad_request(
                        "Upgrade the control plane to manage the worker queue / 请升级控制面以管理执行者队列",
                    )),
                };
            }
        }
        let version = &mut connection.version;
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
            value["held"] = serde_json::json!(outcome.held);
            value["node_status"] = serde_json::json!(outcome.node_status);
            let places = outcome
                .held
                .iter()
                .map(|(name, n)| format!("{name} ({n})"))
                .collect::<Vec<_>>()
                .join(", ");
            let reason = if places.is_empty() {
                self.locale
                    .pick("前面还有其他请求。", "Earlier requests are waiting.")
                    .to_owned()
            } else {
                self.locale.pick(
                    format!("名额占用情况为 {places}。"),
                    format!("Worker places held by {places}."),
                )
            };
            value["message"] = Value::String(self.locale.pick(
                format!("正在排队，第 {} 位。{reason}", entry.position),
                format!("Waiting in position {}. {reason}", entry.position),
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
            prompt: prompt.into(),
            origin: String::new(),
            target: None,
            unknown: false,
            worker: None,
            worker_session: None,
            filed: None,
            expires,
        };
        self.admission(Action::Stage(uuid.to_string(), brief))
            .await?;
        Ok(())
    }

    pub(super) async fn worker_receipt_missing(&self, id: String) -> Result<(), IpcError> {
        self.admission(Action::Missing(id)).await.map(|_| ())
    }

    pub(super) async fn worker_unknown(&self, id: String) -> Result<(), IpcError> {
        self.admission(Action::Finished(id, None)).await.map(|_| ())
    }

    pub(super) async fn worker_started(
        &self,
        id: String,
        worker: SenatorName,
        session: String,
    ) -> Result<(), IpcError> {
        self.admission(Action::Finished(id, Some((worker, session))))
            .await?;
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
            if b.unknown {
                return Err(IpcError::bad_request(
                    "Launch result unknown. Check the sessions before filing. / 启动结果未知，请先检查会话。",
                ));
            }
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
                        body: b.prompt.to_string(),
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
            if b.unknown {
                value["briefs"][&id]["status"] =
                    serde_json::json!(self.locale.pick("结果未知", "result unknown"));
            } else if b.worker.is_some() && b.filed.is_none() {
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
        let retry = if let RestoreCause::Queued(saved) = cause {
            Some(saved)
        } else {
            None
        };
        if let Some(saved) = retry
            && (saved.term != auth.term()
                || session.session_id != saved.session
                || session.incarnation != saved.incarnation)
        {
            return Err(IpcError::bad_request(
                "Restore target or chair changed / 恢复目标或主席已变更",
            ));
        }
        let person =
            *selector == SessionSelector::default() && matches!(cause, RestoreCause::Direct);
        let automatic_pause = cause.automatic_pause();
        if let Some(at) = automatic_pause
            && (!self.config.resume_on_start
                || !self
                    .store
                    .paused(&session.agent)
                    .map_err(internal)?
                    .is_some_and(|p| p.phase.is_none() && p.paused_at.timestamp_millis() == at))
        {
            return Err(IpcError::bad_request(
                "Automatic resume disabled or pause changed / 自动恢复已关闭或暂停记录已变更",
            ));
        }
        // A lost reply may have queued the pause already. Reuse the
        // same ID on reconnect and after a restart.
        let id = match (retry, automatic_pause) {
            (Some(saved), _) => saved.id.clone(),
            (None, Some(at)) => format!("restore-auto-{}-{at}", session.agent),
            _ => format!("restore-{}", EventId::new()),
        };
        let mut claim = retry
            .map(serde_json::to_string)
            .transpose()
            .map_err(IpcError::internal)?;
        if !person && retry.is_none() {
            let intent = Restore {
                id: id.clone(),
                selector: selector.clone(),
                term: auth.term(),
                agent: session.agent.clone(),
                session: session.session_id.clone(),
                incarnation: session.incarnation,
                model: model.clone(),
                automatic_pause,
            };
            let record = serde_json::to_string(&intent).map_err(IpcError::internal)?;
            self.store
                .insert_spawn_attempt(
                    &id,
                    &record,
                    chrono::Utc::now().timestamp_millis() + 7 * 86_400_000,
                )
                .map_err(internal)?;
            // A lost queue reply may race a poll for this same pause.
            // Both paths must consume the same saved intent before launch.
            if automatic_pause.is_some() {
                claim = Some(record);
            }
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
        if let Some(record) = claim
            && !self
                .store
                .advance_spawn_attempt(&id, &record, "null")
                .map_err(internal)?
        {
            return Err(IpcError::bad_request(
                "Restore already claimed / 恢复请求已处理",
            ));
        }
        Ok(permit)
    }

    async fn retry_restore(&self, entry: Entry) -> Result<(), IpcError> {
        let saved = self.store.spawn_attempt(&entry.id).map_err(internal)?;
        if let Some(intent) = saved.and_then(|s| serde_json::from_str::<Restore>(&s).ok()) {
            let name = AliasName::bare(intent.agent.clone());
            let cause = RestoreCause::Queued(&intent);
            let result = if intent.automatic_pause.is_some() {
                self.resume_with(&name, intent.model.clone(), cause)
                    .await
                    .map(|_| ())
            } else {
                let caller = self.queued_caller(
                    &intent.selector,
                    &entry.committee,
                    intent.term.as_ref().map(|t| &t.0),
                )?;
                self.restore_inner(&caller, &name, intent.model.clone(), None, cause)
                    .await
                    .map(|_| ())
            };
            if result.as_ref().is_err_and(|e| {
                matches!(
                    e.code.as_str(),
                    "worker_waiting" | codes::MACHINE_OFFLINE | codes::SERVER
                )
            }) {
                return Ok(());
            }
            if let Some(at) = intent.automatic_pause
                && let Some(mut record) = self.store.auto_resume(&intent.agent).map_err(internal)?
                && record.paused_at.timestamp_millis() == at
            {
                record.at = chrono::Utc::now();
                record.outcome = if result.is_ok() {
                    ipc::AutoResumeOutcome::Resumed
                } else {
                    ipc::AutoResumeOutcome::Failed
                };
                record.detail = result.as_ref().err().map(|e| e.message.clone());
                self.store.record_auto_resume(&record).map_err(internal)?;
            }
            if let Err(error) = result {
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

    #[cfg(test)]
    pub(super) async fn drain_workers(&self) -> Result<(), IpcError> {
        self.resume_followups().await?;
        self.drain_queue().await
    }

    async fn drain_queue(&self) -> Result<(), IpcError> {
        let poll = self.admission(Action::Poll).await?;
        let deferred = std::mem::take(&mut *lock(&self.workers.deferred));
        for pause in deferred.into_values() {
            if self.store.paused(&pause.agent).map_err(internal)?.as_ref() == Some(&pause) {
                on_heap(|| self.resume_startup_pause(&pause)).await;
            }
        }
        if !poll.unfiled.is_empty() {
            // Only the worker's own machine can confirm retirement.
            // A stopped session with a resumable record still owns its task.
            for (id, (agent, session)) in poll.unfiled {
                if self
                    .store
                    .worker_retired(&agent, session.as_deref())
                    .map_err(internal)?
                {
                    self.admission(Action::Retired(id)).await?;
                }
            }
        }
        for entry in poll.waiting {
            if entry.wake {
                let still_waiting = if let Some(sid) = entry.id.strip_prefix("wake-")
                    && let Some(s) = self.store.session(sid).map_err(internal)?
                {
                    let phase = self.store.sleeping_phase(sid).map_err(internal)?;
                    s.committee() == Some(&entry.committee)
                        && !self.worker_exempt(&entry.committee, &s.agent)
                        && self
                            .store
                            .pending_for(&s.agent, &entry.committee)
                            .map_err(internal)?
                            .iter()
                            .any(|item| {
                                self.may_wake(item, phase)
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
    let followups = async {
        loop {
            if let Err(error) = shared.resume_followups().await {
                tracing::warn!(%error,"reading worker follow-ups");
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    let queue = async {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if let Err(error) = shared.drain_queue().await {
                tracing::debug!(%error,"worker queue unavailable");
            }
        }
    };
    tokio::select! {
        _=shutdown.changed()=>(),
        _=followups=>(),
        _=queue=>(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn review_limit_unknown() -> anyhow::Result<()> {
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
            origin: String::new(),
            target: None,
            unknown: false,
            worker: None,
            worker_session: None,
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
        let guard = s.spawn_attempts.enter(&id).await;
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
        assert!(s.store.insert_spawn_attempt(&id, &record.to_string(), 0)?);
        drop(guard);
        s.store.prune_delivery(Default::default())?;
        assert!(s.store.spawn_attempt(&id)?.is_none());
        s.drain_workers().await?;
        let list = s
            .admission(Action::Inspect {
                committee: c,
                actor,
                cancel: None,
            })
            .await?;
        assert!(list.briefs.get(&id).is_some_and(|b| b.unknown));
        Ok(())
    }
    #[tokio::test]
    async fn review_limit_retired() -> anyhow::Result<()> {
        check_task_retirement(false).await
    }

    #[tokio::test]
    async fn extra_limit_switch() -> anyhow::Result<()> {
        check_task_retirement(true).await
    }

    async fn check_task_retirement(switch: bool) -> anyhow::Result<()> {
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

        let (owner, host, session) = hosts.pop().unwrap();
        let s = shared;
        let worker = session.agent.clone();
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
            origin: String::new(),
            target: None,
            unknown: false,
            worker: None,
            worker_session: None,
            filed: None,
            expires: i64::MAX,
        };

        s.admission(Action::Stage(id.clone(), brief)).await?;
        assert!(
            s.reserve_worker(&c, &id, actor.clone(), Source::Agent)
                .await
                .is_err()
        );
        let mut owner = Some(owner);
        if switch {
            drop(hosts.pop());
        } else {
            drop(owner.take());
            s.store
                .set_session_state(&session.session_id, SessionState::Ended)?;
        }
        let _permit = s
            .reserve_worker(&c, &id, actor.clone(), Source::Queued)
            .await?;
        s.worker_started(id.clone(), worker, session.session_id.clone())
            .await?;
        s.drain_workers().await?;
        let before = s
            .admission(Action::Inspect {
                committee: c.clone(),
                actor: actor.clone(),
                cancel: None,
            })
            .await?;
        assert!(before.briefs.contains_key(&id), "still bound");
        let retiring = if switch {
            let notice = NewEvent::new(c.clone(), Kind::Note, Address::Committee, "same seat");
            let next = SessionUpsert {
                session_id: "new-native".into(),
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
                agent: session.agent.clone(),
                agent_source: AgentSource::Harness,
            };
            s.store
                .switch_hosted_session(&session, &next, &host, &notice)?;
            assert_eq!(s.store.session_host("new-native")?, Some(host));
            assert_eq!(s.occupancy()?[&c], 8);
            s.drain_workers().await?;
            let list = s
                .admission(Action::Inspect {
                    committee: c.clone(),
                    actor: actor.clone(),
                    cancel: None,
                })
                .await?;
            assert!(list.briefs.contains_key(&id), "lost live seat task");
            drop(owner.take());
            s.store
                .set_session_state(&next.session_id, SessionState::Ended)?;
            next.session_id
        } else {
            session.session_id
        };
        assert!(
            s.store
                .retire_session(&retiring, &Paths::new(dir.path()))?
                .is_some()
        );
        s.drain_workers().await?;
        let list = s
            .admission(Action::Inspect {
                committee: c,
                actor,
                cancel: None,
            })
            .await?;
        assert!(!list.briefs.contains_key(&id));
        Ok(())
    }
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
            origin: String::new(),
            target: None,
            unknown: false,
            worker: None,
            worker_session: None,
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
        let guard = s.spawn_attempts.enter(&id).await;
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
        s.worker_started(id.clone(), worker.clone(), "fixture".into())
            .await?;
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

    #[tokio::test]
    async fn worker_limit_disabled_message_wake_leaves_mail_pending() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let c: CommitteeId = "west".parse()?;
        let agent: SenatorName = "claude-mail".parse()?;
        let front = machines::tests::test_front_configured(dir.path(), "studio", None, |_, cfg| {
            cfg.hibernation.wake_on_message = false;
            cfg.worker_limits
                .insert("west".into(), 1.try_into().unwrap());
        })
        .await;
        let s = front.primary();
        let host = EventId::new();
        let session = s.store.register_hosted_session(
            &crate::state::SessionUpsert {
                session_id: "mail".into(),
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
                agent: agent.clone(),
                agent_source: AgentSource::Session,
            },
            &host,
            &c,
            crate::state::HostedRegistration {
                cursor: None,
                model: &Default::default(),
                review_mode: None,
                private_codex: false,
                project: Default::default(),
            },
        )?;
        assert!(s.store.begin_hibernation(&session, &host)?);
        let intent = s.store.paused(&agent)?.unwrap();
        s.store.mark_host_gone(&session.session_id, &host)?;
        assert!(
            s.store
                .transition_sleep(&intent, Some(ipc::Hibernation::Hibernated))?
        );
        let event = NewEvent::new(c.clone(), Kind::Request, Address::Speaker, "work")
            .to(Address::senator(&agent))
            .into_event(Seq(5), chrono::Utc::now());
        s.store.enqueue(&agent, &event)?;
        let held = s
            .reserve_worker(&c, "first", "chair".into(), Source::Agent)
            .await?;
        assert!(
            matches!(s.reserve_worker(&c,"wake-mail",agent.to_string(),Source::Message).await,Err(e) if e.code=="worker_waiting")
        );
        drop(held);
        s.drain_workers().await?;
        assert_eq!(s.store.pending_for(&agent, &c)?.len(), 1);
        let _grant = s
            .reserve_worker(&c, "next", "chair".into(), Source::Agent)
            .await?;
        Ok(())
    }

    #[test]
    fn worker_limit_unfiled_or_unknown_survives_journal_expiry() -> anyhow::Result<()> {
        let config = BridgeConfig::new("http://127.0.0.1", "test", "alice".parse()?);
        let committee: CommitteeId = "west".parse()?;
        let chair: SenatorName = "lead".parse()?;
        let actor = Address::senator(&chair).in_text();
        for unknown in [true, false] {
            let mut q = Ledger::default();
            let id = "job".to_string();
            let link = Link {
                chair: chair.clone(),
                parent: Seq(1),
                grant: Seq(2),
                notice: EventId::new(),
            };
            q.line.push(Entry {
                id: id.clone(),
                node: "local".into(),
                actor: actor.clone(),
                committee: committee.clone(),
                queued_ms: 1,
                position: 1,
                link: Some(link.clone()),
                wake: false,
            });
            q.claimed.insert(id.clone());
            q.briefs.insert(
                id.clone(),
                Brief {
                    committee: committee.clone(),
                    origin: "local".into(),
                    target: Some("local".into()),
                    link,
                    prompt: "keep".into(),
                    unknown: false,
                    worker: None,
                    worker_session: None,
                    filed: None,
                    expires: 2,
                },
            );
            let end = if unknown {
                Action::Finished(id.clone(), None)
            } else {
                Action::Finished(id.clone(), Some(("worker".parse()?, "fixture".into())))
            };
            q.apply("local", end, &Counts::new(), &config, 3)?;
            let list = q.apply(
                "local",
                Action::Inspect {
                    committee: committee.clone(),
                    actor: actor.clone(),
                    cancel: None,
                },
                &Counts::new(),
                &config,
                4,
            )?;
            assert!(list.waiting.is_empty());
            assert_eq!(list.briefs[&id].unknown, unknown);
            assert_eq!(&*list.briefs[&id].prompt, "keep");
            if !unknown {
                q.apply("local", Action::Retired(id), &Counts::new(), &config, 5)?;
                assert!(q.briefs.is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn worker_limit_only_a_valid_machines_reply_establishes_legacy_support() {
        let old = serde_json::json!({"local":"studio","machines":[]});
        assert!(!worker_support(Reply::ok(&old)).unwrap());
        assert!(
            worker_support(Reply::err(IpcError::new(codes::MACHINE_OFFLINE, "offline"))).is_err()
        );
        assert!(worker_support(Reply::ok(&serde_json::json!({}))).is_err());
        assert!(
            worker_support(Reply::ok(
                &serde_json::json!({"local":"studio","machines":[],"worker_admission":"false"})
            ))
            .is_err()
        );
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
        let order = s
            .reserve_worker(&c, "order", "chair".into(), Source::Automatic)
            .await
            .err()
            .unwrap();
        assert!(order.message.contains("All worker places are taken"));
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
            Some(("device-east", None, Counts::new())),
            start("job", false, false, false),
        )?;
        assert!(granted.version.is_some());
        drop(front);
        let front = machines::tests::test_front_with(dir.path(), "studio", None).await;
        let s = front.primary();
        let stale = s.decide(
            "east",
            Some(("device-east", None, Counts::new())),
            Action::Poll,
        )?;
        assert!(stale.resync);
        assert_eq!(stale.version, granted.version);
        let list = || Action::Inspect {
            committee: c.clone(),
            actor: "lead".into(),
            cancel: None,
        };
        assert_eq!(s.admission(list()).await?.held["east"], 1);
        // Even before publication of the pairing service the persisted
        // grant participates in the first admission after restart.
        let mut permits = Vec::new();
        for i in 0..7 {
            permits.push(
                s.reserve_worker(&c, &i.to_string(), "lead".into(), Source::Agent)
                    .await?,
            );
        }
        assert!(
            matches!(s.reserve_worker(&c,"extra","lead".into(),Source::Agent).await,Err(e) if e.code=="worker_waiting")
        );
        senate_keystore::keychain::use_fake();
        let (service, _listener) =
            crate::remote::Service::for_test(&dir.path().join("remote")).await?;
        assert!(front.remote.set(service).is_ok());
        assert!(!s.admission(list()).await?.held.contains_key("east"));
        assert!(
            s.decide(
                "east",
                Some(("device-east", granted.version, Counts::new())),
                Action::Poll
            )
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
