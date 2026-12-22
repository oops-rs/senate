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

pub(super) struct Permit<'a>(&'a Workers, CommitteeId);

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
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct Ledger {
    nodes: BTreeMap<String, Counts>,
    line: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
enum Action {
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
        match action {
            Action::Start {
                id,
                committee,
                actor,
                wake,
                person,
                retry,
            } => {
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
                        self.line.remove(i);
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
                    self.line.remove(i);
                }
                for e in self.line.iter().filter(|e| e.committee == committee) {
                    reply.waiting.push(Entry {
                        position: reply.waiting.len() + 1,
                        ..e.clone()
                    });
                }
                for (name, counts) in &self.nodes {
                    if let Some(n) = counts.get(&committee) {
                        reply.held.insert(name.clone(), *n);
                    }
                }
            }
            Action::Poll => {
                let mut seen = BTreeSet::new();
                for e in &self.line {
                    if seen.insert(&e.committee) && e.node == node && (e.wake || free(&e.committee))
                    {
                        reply.waiting.push(e.clone());
                    }
                }
            }
            Action::Remove(id) => self.line.retain(|e| e.node != node || e.id != id),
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
        for (s, id) in self.store.hosted_sessions().map_err(internal)? {
            if let Some(c) = s.committee()
                && s.state != SessionState::Ended
                && !self.worker_exempt(c, &s.agent)
                && crate::host::running(&paths, &id).map_err(IpcError::internal)?
                && self.store.paused(&s.agent).map_err(internal)?.is_none()
            {
                *counts.entry(c.clone()).or_default() += 1;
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
        let current = guard.as_ref().unwrap();
        let mut next = current.clone();
        for retired in &self.config.retired_worker_nodes {
            next.nodes.remove(retired);
            next.line.retain(|e| &e.node != retired);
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
        Ok(Permit(&self.workers, c.clone()))
    }

    pub(super) async fn worker_queue(
        &self,
        session: &SessionSelector,
        committee: CommitteeId,
        cancel: Option<String>,
    ) -> Result<Value, IpcError> {
        let auth = self.authorize_spawn(session, None).await?;
        auth.check_target(&committee, false)?;
        let outcome = self
            .admission(Action::Inspect {
                committee,
                actor: auth.actor(),
                cancel,
            })
            .await?;
        serde_json::to_value(outcome).map_err(IpcError::internal)
    }

    pub(super) async fn remove_waiter(&self, id: String) -> Result<(), IpcError> {
        self.admission(Action::Remove(id)).await.map(|_| ())
    }
}

impl Shared {
    pub(super) async fn drain_workers(&self) -> Result<(), IpcError> {
        for entry in self.admission(Action::Poll).await?.waiting {
            if entry.wake {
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
