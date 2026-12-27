//! The senator loop: one A2A agent seated on one or more committees.
//!
//! # What it answers
//!
//! Only what is put to it (`A2aSenator::is_for_me`):
//!
//! - a root `question` or `request` with its senator in `to`;
//! - in a thread it owns (its root was such a question or request), a
//!   message with its senator in `to`, or an undirected one from the
//!   thread's asker (a reply typed in the thread).
//!
//! Never its own events, never a message naming an address form this
//! build does not know, never a provisional answer, never anything in a
//! thread a person took over or that was archived. A root the Speaker
//! must triage first waits for the verdict as a bridge's delivery does
//! ([`senate_core::task`]): `needs_human` drops it, no verdict within
//! [`TRIAGE_WAIT_SECS`] lets it through.
//!
//! # Threads and tasks
//!
//! A Senate thread is one A2A conversation: `(committee, root)` maps to a
//! `contextId`, `senate:<committee>:<root>` unless the agent assigns its
//! own, and to the task waiting on input, if any ([`A2aThread`]). Turns in
//! one thread run one at a time, in log order; turns in different threads
//! run concurrently, at most [`SeatConfig::max_concurrent_turns`] at once.
//!
//! | A2A | Senate, in the thread |
//! | --- | --- |
//! | turn starts | `status` processing (titled from the root) |
//! | `working` | `status` processing, its status text as the step, at most every [`SeatConfig::status_debounce`] |
//! | `input-required`, `auth-required` | a `question` to the asker with the agent's prompt, then an escalation (`status` suspended) to a person, or `status` active for an agent; the task stays mapped, so the reply continues it |
//! | `completed`, or a direct message | `answer` with the artifacts' text, then `status` active |
//! | `failed`, `canceled`, `rejected`, an error | `answer` saying so, then `status` active |
//!
//! # Actions
//!
//! A root `request` carrying an approved action's dispatch
//! ([`senate_core::action`], addressed to exactly this senator, its id the
//! derived one) is sent as the canonical text part (its body) plus a
//! structured data part (the [`ActionDispatchPayload`] as JSON). Before the
//! agent sees it the seat writes one durable `started` receipt, keyed on
//! the dispatch id so a retry stores it once; if that cannot be written,
//! nothing runs. `completed` or `failed` is written only from the A2A
//! task's terminal protocol state (`completed`; `failed`, `canceled`,
//! `rejected`), never from the agent's text, a direct message, a timeout
//! or a lost connection: those leave the action `started` for a person to
//! reconcile. An expired action is not started.
//!
//! # Delivery
//!
//! At most once: the senator's `delivered` cursor moves past a message
//! when it is taken, so a restart never sends one to the agent twice. A
//! seat new to a committee starts at the committee's head.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::bail;
use futures::StreamExt as _;
use senate_core::api::{self, Heartbeat};
use senate_core::event::is_provisional;
use senate_core::task::{TRIAGE_WAIT_SECS, TriagePayload, TriageVerdict, needs_triage};
use senate_core::{
    ActionDispatchPayload, ActionReceipt, Address, BatchReceiptPhase, CommitteeId, DutyPayload,
    Event, Kind, NewEvent, People, SenatorName, Seq, StatusPayload, StatusState, Step, meta,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::client::{A2aClient, Attribution, Sent};
use crate::duty::{from_card, truncate};
use crate::protocol::{Artifact, Message, Part, TaskState, Update, parts_text};
use crate::senate::{SenateApi, StreamItem};

/// Longest answer posted; the rest is cut with a note.
pub const MAX_ANSWER_CHARS: usize = 60_000;
/// The server pings every [`api::SSE_PING_SECS`]; a stream silent for this
/// long is reopened.
const KEEPALIVE: Duration = Duration::from_secs(api::SSE_PING_SECS * 3);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A thread's worker with nothing to do for this long ends; the thread's
/// mapping stays.
const WORKER_IDLE: Duration = Duration::from_secs(300);
/// How long shutdown waits for turns to say they stopped.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// How the senator sits.
#[derive(Debug, Clone)]
pub struct SeatConfig {
    /// The senator the agent sits as, and the name it is addressed by.
    /// Must not be a person. (The server gives aliases only to coding
    /// sessions' generated names; an A2A senator's name is chosen, so it
    /// needs none.)
    pub senator: SenatorName,
    pub committees: Vec<CommitteeId>,
    /// Its duty; `None` derives one from the Agent Card.
    pub duty: Option<String>,
    /// Initial and maximum retry delays for the committee stream.
    pub stream_backoff: (Duration, Duration),
    pub heartbeat: Duration,
    /// Least time between two progress statuses in one thread.
    pub status_debounce: Duration,
    /// Longest one turn may take before it is canceled.
    pub turn_timeout: Duration,
    /// How often a task is polled when the agent does not stream.
    pub poll_interval: Duration,
    /// Longest a root waits for a triage verdict before timing out.
    pub triage_wait: Duration,
    pub max_concurrent_turns: usize,
}

impl SeatConfig {
    pub fn new(senator: SenatorName, committees: Vec<CommitteeId>) -> Self {
        Self {
            senator,
            committees,
            duty: None,
            stream_backoff: (Duration::from_secs(1), MAX_BACKOFF),
            heartbeat: Duration::from_secs(30),
            status_debounce: Duration::from_secs(3),
            turn_timeout: Duration::from_secs(600),
            poll_interval: Duration::from_secs(2),
            triage_wait: Duration::from_secs(TRIAGE_WAIT_SECS),
            max_concurrent_turns: 4,
        }
    }
}

/// A Senate thread.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ThreadKey {
    pub committee: CommitteeId,
    pub root: Seq,
}

/// Metadata key under which the A2A senator persists its server-issued
/// `contextId` and task state on the Senate events it posts, so a restart
/// recovers the exact A2A conversation and pending task.
const A2A_META_KEY: &str = "a2a";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedA2aState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_task_id: Option<String>,
}

/// The A2A conversation a Senate thread is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct A2aThread {
    /// Server-issued A2A `contextId`, learned from the agent's first response
    /// and omitted on the first send of a fresh thread.
    pub context_id: Option<String>,
    /// The task waiting on input: the next message continues it.
    pub task_id: Option<String>,
    /// The last task that finished, referenced by the next one.
    pub last_task_id: Option<String>,
    /// Who put the thread to the senator (whom it answers).
    pub asker: Address,
    /// A person took it over, or it was archived: nothing more is sent.
    pub closed: bool,
    /// The chair of another committee asked: what is said to it takes no
    /// metadata, so the A2A state goes on the statuses, which stay here.
    across: bool,
}

impl A2aThread {
    fn new(root: &Event) -> Self {
        Self {
            context_id: None,
            task_id: None,
            last_task_id: None,
            asker: author(root).clone(),
            closed: false,
            across: root.is_chair_discussion(),
        }
    }

    fn persisted(&self) -> PersistedA2aState {
        PersistedA2aState {
            context_id: self.context_id.clone(),
            task_id: self.task_id.clone(),
            last_task_id: self.last_task_id.clone(),
        }
    }
}

/// Every thread the senator has taken, by key.
#[derive(Debug, Clone, Default)]
pub struct Threads(Arc<Mutex<BTreeMap<ThreadKey, A2aThread>>>);

impl Threads {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<ThreadKey, A2aThread>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self, key: &ThreadKey) -> Option<A2aThread> {
        self.lock().get(key).cloned()
    }

    pub fn snapshot(&self) -> BTreeMap<ThreadKey, A2aThread> {
        self.lock().clone()
    }

    fn update(&self, key: &ThreadKey, f: impl FnOnce(&mut A2aThread)) {
        if let Some(thread) = self.lock().get_mut(key) {
            f(thread);
        }
    }
}

/// One message taken for the agent.
#[derive(Debug, Clone)]
struct Job {
    event: Event,
}

struct Worker {
    jobs: mpsc::UnboundedSender<Job>,
    cancel: CancellationToken,
}

/// A local runtime that accepts a Senate turn and returns a single text reply.
/// The seat owns delivery, triage, cursors and thread routing for either runtime.
#[async_trait::async_trait]
pub trait TextAgent: Send + Sync {
    async fn prompt(&self, text: String) -> anyhow::Result<String>;
}

enum Agent {
    Remote(Box<A2aClient>),
    Text(Arc<dyn TextAgent>),
}

/// How many turns a seat is working on now: a host's view of whether the
/// agent is busy, without reading the log.
#[derive(Debug, Clone, Default)]
pub struct Activity(Arc<std::sync::atomic::AtomicUsize>);

impl Activity {
    pub fn turns(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn enter(&self) -> ActiveTurn {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        ActiveTurn(self.clone())
    }
}

struct ActiveTurn(Activity);

impl Drop for ActiveTurn {
    fn drop(&mut self) {
        (self.0)
            .0
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connection {
    Connecting,
    Online,
    Disconnected,
    AgentFailed,
}

struct Inner {
    api: Arc<dyn SenateApi>,
    agent: Agent,
    connection: Option<tokio::sync::watch::Sender<Connection>>,
    config: SeatConfig,
    me: Address,
    person: senate_core::Name,
    person_kind: std::sync::RwLock<senate_core::PrincipalKind>,
    people: std::sync::RwLock<People>,
    triaged: std::sync::atomic::AtomicBool,
    threads: Threads,
    activity: Activity,
    workers: Mutex<BTreeMap<ThreadKey, Worker>>,
    turns: Semaphore,
    tasks: Mutex<JoinSet<()>>,
}

/// An A2A agent seated as a senator.
pub struct A2aSenator {
    api: Arc<dyn SenateApi>,
    agent: Agent,
    connection: Option<tokio::sync::watch::Sender<Connection>>,
    config: SeatConfig,
    threads: Threads,
    activity: Activity,
}

impl A2aSenator {
    pub fn new(api: Arc<dyn SenateApi>, a2a: A2aClient, config: SeatConfig) -> Self {
        Self {
            api,
            agent: Agent::Remote(Box::new(a2a)),
            connection: None,
            config,
            threads: Threads::default(),
            activity: Activity::default(),
        }
    }

    pub fn with_text_agent(
        api: Arc<dyn SenateApi>,
        agent: Arc<dyn TextAgent>,
        config: SeatConfig,
    ) -> Self {
        Self {
            api,
            agent: Agent::Text(agent),
            config,
            threads: Threads::default(),
            activity: Activity::default(),
            connection: None,
        }
    }

    /// Observe a single committee seat without polling the presence log.
    pub fn observe_connection(
        mut self,
        connection: tokio::sync::watch::Sender<Connection>,
    ) -> Self {
        self.connection = Some(connection);
        self
    }

    /// The thread ↔ A2A mapping, live while the senator runs.
    pub fn threads(&self) -> Threads {
        self.threads.clone()
    }

    /// The turns in flight, live while the senator runs.
    pub fn activity(&self) -> Activity {
        self.activity.clone()
    }

    /// The duty the seat posts: the configured one, else the card's.
    pub fn duty(&self) -> Option<String> {
        match &self.config.duty {
            Some(duty) => Some(senate_core::duty::normalize(duty)),
            None => match &self.agent {
                Agent::Remote(client) => client.card().and_then(from_card),
                Agent::Text(_) => None,
            },
        }
        .filter(|d| !d.is_empty())
        .map(|d| truncate(&d, senate_core::duty::MAX_DUTY_CHARS))
    }

    fn into_inner(self, me: api::Me) -> Arc<Inner> {
        Arc::new(Inner {
            me: Address::senator(&self.config.senator),
            person: me.person,
            person_kind: std::sync::RwLock::new(me.person_kind),
            people: std::sync::RwLock::new(me.people),
            triaged: std::sync::atomic::AtomicBool::new(me.triaged),
            turns: Semaphore::new(self.config.max_concurrent_turns.max(1)),
            api: self.api,
            agent: self.agent,
            connection: self.connection,
            config: self.config,
            threads: self.threads,
            activity: self.activity,
            workers: Mutex::new(BTreeMap::new()),
            tasks: Mutex::new(JoinSet::new()),
        })
    }

    /// Sit until `shutdown`: seat on each committee, follow its stream,
    /// answer what is put to the agent, then leave (presence `left`).
    pub async fn run(self, shutdown: CancellationToken) -> anyhow::Result<()> {
        if self.config.committees.is_empty() {
            bail!("an A2A senator needs at least one committee");
        }
        let me = tokio::select! {
            result = self.api.me() => result?,
            () = shutdown.cancelled() => return Ok(()),
        };
        if me.people.is_person(&self.config.senator) {
            bail!(
                "{} is a person in this Senate; an A2A agent sits as an agent of its own",
                self.config.senator
            );
        }
        let duty = self.duty();
        let inner = self.into_inner(me);
        let mut follows = JoinSet::new();
        for committee in inner.config.committees.clone() {
            let start = tokio::select! {
                result = inner.seat(&committee, duty.as_deref()) => result?,
                () = shutdown.cancelled() => break,
            };
            follows.spawn(follow(inner.clone(), committee, start, shutdown.clone()));
        }
        shutdown.cancelled().await;
        while follows.join_next().await.is_some() {}
        // Turns were canceled with the shutdown token: let them say so.
        let mut tasks = std::mem::take(&mut *lock(&inner.tasks));
        let _ = tokio::time::timeout(SHUTDOWN_GRACE, async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
        Ok(())
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Inner {
    fn senator(&self) -> &SenatorName {
        &self.config.senator
    }

    fn people(&self) -> People {
        self.people
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn is_own_person_direct(&self, event: &Event) -> bool {
        let is_human = self
            .person_kind
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_person();
        if !is_human
            || event.is_simulated()
            || event
                .source
                .as_ref()
                .is_some_and(|s| s.simulated || s.sender_is_bot)
        {
            return false;
        }
        let own = Address::senior(&self.person);
        (event.from == own && event.on_behalf_of.is_none())
            || (event.from == Address::Speaker
                && event.on_behalf_of.as_ref() == Some(&own)
                && (event
                    .source
                    .as_ref()
                    .is_some_and(|s| !s.simulated && !s.sender_is_bot)
                    || !event.meta.contains_key(meta::ACTED_BY)))
    }

    /// Refresh `/v1/me` after an `office` SSE notice; returns `true` when
    /// `triaged` transitioned `true -> false`.
    async fn refresh_office(&self) -> bool {
        let me = match self.api.me().await {
            Ok(me) => me,
            Err(error) => {
                tracing::debug!("could not refresh /v1/me on office notice: {error:#}");
                return false;
            }
        };
        *self.person_kind.write().unwrap_or_else(|e| e.into_inner()) = me.person_kind;
        *self.people.write().unwrap_or_else(|e| e.into_inner()) = me.people;
        let was_triaged = self
            .triaged
            .swap(me.triaged, std::sync::atomic::Ordering::Relaxed);
        was_triaged && !me.triaged
    }

    /// Take the seat on `committee`: presence, then duty. Returns where
    /// to follow the log from.
    async fn seat(&self, committee: &CommitteeId, duty: Option<&str>) -> anyhow::Result<Seq> {
        let cursor = self
            .api
            .cursor(committee, api::CURSOR_DELIVERED, self.senator())
            .await?;
        let presence = self.api.presence(committee).await?;
        let start = if cursor == Seq::ZERO {
            presence.head
        } else {
            cursor.min(presence.head)
        };
        self.api
            .heartbeat(committee, &self.heartbeat(start, false))
            .await?;
        if let Some(duty) = duty
            && presence.duties.get(self.senator()).map(String::as_str) != Some(duty)
        {
            let note = DutyPayload {
                senator: self.senator().clone(),
                duty: duty.to_owned(),
            }
            .note(committee.clone(), self.me.clone());
            if let Err(error) = self.api.append(&note).await {
                tracing::warn!(%committee, "could not post the duty: {error:#}");
            }
        }
        tracing::info!(%committee, senator = %self.senator(), after = %start, "seated");
        Ok(start)
    }

    fn heartbeat(&self, cursor: Seq, left: bool) -> Heartbeat {
        Heartbeat {
            dir: None,
            branch: None,
            hosted: None,
            agent: self.senator().clone(),
            sessions: u32::from(!left),
            cursor,
            left,
            paused: false,
        }
    }

    /// Whether `event` is put to this senator (module docs). Reads (and
    /// for a root, records) the thread it is in.
    async fn is_for_me(&self, event: &Event) -> bool {
        if event.from == self.me
            || names_unknown_address(event)
            || is_provisional(event)
            || !matches!(
                event.kind,
                Kind::Question | Kind::Request | Kind::Answer | Kind::Note | Kind::Chat
            )
        {
            return false;
        }
        let directed = event.is_directed_to(&self.me);
        let Some(root) = event.thread.filter(|root| *root != event.seq) else {
            return directed && matches!(event.kind, Kind::Question | Kind::Request);
        };
        let key = ThreadKey {
            committee: event.committee.clone(),
            root,
        };
        let thread = match self.threads.get(&key) {
            Some(thread) => thread,
            // A thread from before a restart: its root and persisted A2A
            // metadata say whether it is this senator's and what server-issued
            // context/task to continue.
            None if directed || event.to.is_empty() => match self.recover(&key).await {
                Some(thread) => thread,
                None => return false,
            },
            None => return false,
        };
        if thread.closed {
            return false;
        }
        directed || (event.to.is_empty() && author(event) == &thread.asker)
    }

    /// The thread of `key` from its root and any persisted A2A state written
    /// by this senator, when the root was put to this senator.
    async fn recover(&self, key: &ThreadKey) -> Option<A2aThread> {
        let events = match self.api.thread(&key.committee, key.root).await {
            Ok(events) => events,
            Err(error) => {
                tracing::warn!(committee = %key.committee, root = %key.root, "reading a thread for recovery: {error:#}");
                return None;
            }
        };
        let root = events.iter().find(|e| e.seq == key.root)?;
        if !(matches!(root.kind, Kind::Question | Kind::Request) && root.is_directed_to(&self.me)) {
            return None;
        }
        let mut thread = A2aThread::new(root);
        for event in &events {
            if event.kind == Kind::Status
                && StatusPayload::of(event)
                    .is_some_and(|st| st.takeover.is_some() || st.state == StatusState::Archived)
            {
                thread.closed = true;
            }
            if event.from == self.me
                && let Some(raw) = event.meta.get(A2A_META_KEY)
                && let Ok(state) = serde_json::from_value::<PersistedA2aState>(raw.clone())
            {
                if state.context_id.is_some() {
                    thread.context_id = state.context_id;
                }
                thread.task_id = state.task_id;
                if state.last_task_id.is_some() {
                    thread.last_task_id = state.last_task_id;
                }
            }
        }
        Some(
            lock(&self.threads.0)
                .entry(key.clone())
                .or_insert(thread)
                .clone(),
        )
    }

    /// Close a thread: a person took it over or it was archived.
    fn close(&self, key: &ThreadKey) {
        self.threads.update(key, |t| t.closed = true);
        if let Some(worker) = lock(&self.workers).remove(key) {
            worker.cancel.cancel();
        }
    }

    /// Queue `event` on its thread's worker, starting one if needed.
    fn dispatch(self: &Arc<Self>, event: Event, shutdown: &CancellationToken) {
        let key = ThreadKey {
            committee: event.committee.clone(),
            root: event.thread.unwrap_or(event.seq),
        };
        if event.thread.is_none() {
            lock(&self.threads.0)
                .entry(key.clone())
                .or_insert_with(|| A2aThread::new(&event));
        }
        let mut workers = lock(&self.workers);
        let job = Job { event };
        let job = match workers.get(&key) {
            Some(worker) => match worker.jobs.send(job) {
                Ok(()) => return,
                Err(mpsc::error::SendError(job)) => job,
            },
            None => job,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let cancel = shutdown.child_token();
        let _ = tx.send(job);
        workers.insert(
            key.clone(),
            Worker {
                jobs: tx,
                cancel: cancel.clone(),
            },
        );
        drop(workers);
        let inner = self.clone();
        let mut tasks = lock(&self.tasks);
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move { inner.work(key, rx, cancel).await });
    }

    /// One thread's turns, in order.
    async fn work(
        self: Arc<Self>,
        key: ThreadKey,
        mut jobs: mpsc::UnboundedReceiver<Job>,
        cancel: CancellationToken,
    ) {
        loop {
            let job = tokio::select! {
                () = cancel.cancelled() => None,
                job = tokio::time::timeout(WORKER_IDLE, jobs.recv()) => match job {
                    Ok(job) => job,
                    Err(_) => {
                        // Idle: end, unless a job slipped in meanwhile.
                        let mut workers = lock(&self.workers);
                        match jobs.try_recv() {
                            Ok(job) => Some(job),
                            Err(_) => {
                                workers.remove(&key);
                                None
                            }
                        }
                    }
                },
            };
            let Some(job) = job else { return };
            self.turn(&key, job.event, &cancel, chrono::Utc::now).await;
            if cancel.is_cancelled() {
                return;
            }
        }
    }

    /// Send one message to the agent and say in the thread what came of it.
    async fn turn(
        &self,
        key: &ThreadKey,
        event: Event,
        cancel: &CancellationToken,
        action_now: impl Fn() -> chrono::DateTime<chrono::Utc>,
    ) {
        let Ok(_permit) = self.turns.acquire().await else {
            return;
        };
        let Some(thread) = self.threads.get(key) else {
            return;
        };
        if thread.closed || cancel.is_cancelled() {
            return;
        }
        if !self.recheck_delivery(&event, None).await {
            if event.thread.is_none() {
                lock(&self.threads.0).remove(key);
            }
            return;
        }
        let _active = self.activity.enter();
        let attribution = Attribution {
            committee: key.committee.clone(),
            root_seq: key.root,
            event_seq: event.seq,
            from: event.from.clone(),
            on_behalf_of: event.on_behalf_of.clone(),
            kind: event.kind.clone(),
            senator: self.senator().clone(),
        };
        let mut started = StatusPayload::new(StatusState::Processing);
        if event.thread.is_none() {
            started.title = Some(title_of(&event.body));
        }
        started.phase = Some(
            match self.agent {
                Agent::Remote(_) => "preparing delivery to the A2A agent",
                Agent::Text(_) => "preparing delivery to the local agent",
            }
            .to_owned(),
        );
        let action = self.action_of(&event);
        let mut processing = None;
        if let Some(dispatch) = &action {
            if let Some(at) = dispatch
                .spec
                .expires_at
                .filter(|_| dispatch.spec.expired(action_now()))
            {
                self.answer(
                    key,
                    &thread.asker,
                    format!(
                        "The action expired at {}; it was not started.",
                        at.to_rfc3339()
                    ),
                )
                .await;
                let mut done = StatusPayload::new(StatusState::Active);
                done.phase = Some("action expired".to_owned());
                self.status(key, done).await;
                return;
            }
            started.phase = Some("action started".to_owned());
            if !self
                .action_receipt(
                    key,
                    &event,
                    &started,
                    BatchReceiptPhase::Started,
                    None,
                    None,
                )
                .await
            {
                // No durable `started`: nothing runs.
                self.answer(
                    key,
                    &thread.asker,
                    "Could not record that the action started, so it was not run.".to_owned(),
                )
                .await;
                let mut done = StatusPayload::new(StatusState::Active);
                done.phase = Some("action not started".to_owned());
                self.status(key, done).await;
                return;
            }
        } else {
            processing = self.status(key, started).await;
        }

        let mut message = self.message(&thread, &event);
        if let Some(dispatch) = &action {
            message.parts.push(Part {
                data: Some(dispatch.value()),
                media_type: Some("application/json".to_owned()),
                ..Part::default()
            });
        }
        let mut progress = Progress::new(self.config.status_debounce);
        let mut disconnected = false;
        // Posting Processing can block past revocation or expiry. Keep the
        // initial check to avoid announcing already unauthorized work.
        if !self.recheck_delivery(&event, processing.as_ref()).await {
            if event.thread.is_none() {
                lock(&self.threads.0).remove(key);
            }
            if !cancel.is_cancelled() {
                let mut done = StatusPayload::new(StatusState::Active);
                done.phase = Some("delivery authorization could not be confirmed".to_owned());
                self.status(key, done).await;
            }
            return;
        }
        // The durable Started receipt can take several attempts. Its
        // timestamp does not extend the approved execution window.
        if action
            .as_ref()
            .is_some_and(|d| d.spec.expired(action_now()))
        {
            self.answer(
                key,
                &thread.asker,
                "The action expired before delivery and was not run.".to_owned(),
            )
            .await;
            let mut done = StatusPayload::new(StatusState::Active);
            done.phase = Some("action expired".to_owned());
            self.status(key, done).await;
            return;
        }
        let outcome = tokio::select! {
            () = cancel.cancelled() => Outcome::Stopped,
            result = tokio::time::timeout(
                self.config.turn_timeout,
                self.exchange(key, message, &attribution, &mut progress),
            ) => match result {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(error)) if error.is::<crate::client::AgentBusy>() => Outcome::Busy,
                Ok(Err(error)) if self.connection.is_some() && matches!(self.agent, Agent::Remote(_)) => {
                    // A valid RPC rejection leaves the transport available to other turns.
                    // The peer's error body can echo request headers; publish only its code.
                    if let Some(reply) = error.downcast_ref::<crate::protocol::RpcError>() {
                        Outcome::Error(format!("A2A request rejected (code {})", reply.code))
                    } else {
                        disconnected = true;
                        Outcome::Error("A2A exchange failed".into())
                    }
                }
                Ok(Err(error)) => Outcome::Error(format!("{error:#}")),
                Err(_) => Outcome::TimedOut,
            },
        };
        if action.is_some()
            && let Some(phase) = terminal_phase(&outcome, progress.terminal.as_ref())
        {
            let evidence = progress
                .task_id
                .as_ref()
                .map(|id| format!("a2a-task:{id}"))
                .filter(|e| e.chars().count() <= senate_core::action::MAX_ACTION_EVIDENCE_CHARS);
            let detail = progress
                .terminal
                .as_ref()
                .map(|state| format!("A2A task {state}"));
            let mut status = StatusPayload::new(StatusState::Processing);
            status.phase = Some(format!("action {}", phase.wire()));
            self.action_receipt(key, &event, &status, phase, evidence, detail)
                .await;
        }
        self.report(key, &thread, &attribution, progress.task_id, outcome)
            .await;
        if disconnected && let Some(connection) = &self.connection {
            connection.send_replace(Connection::AgentFailed);
        }
    }

    /// The approved action `event` hands this senator: a root request
    /// carrying a dispatch with the derived id, addressed to exactly it.
    fn action_of(&self, event: &Event) -> Option<ActionDispatchPayload> {
        ActionDispatchPayload::of(event).filter(|d| {
            d.id() == event.id && &d.spec.seat == self.senator() && event.to == [self.me.clone()]
        })
    }

    /// Write the action receipt of `phase` on the dispatch `root`, on a
    /// status event whose id is derived from (dispatch, phase): a retry is
    /// stored once. A few tries; `false` when it could not be written.
    async fn action_receipt(
        &self,
        key: &ThreadKey,
        root: &Event,
        status: &StatusPayload,
        phase: BatchReceiptPhase,
        evidence_ref: Option<String>,
        detail: Option<String>,
    ) -> bool {
        let Some(receipt) = ActionReceipt::for_dispatch(root, phase, evidence_ref, detail)
            .filter(|r| r.check().is_ok())
        else {
            return false;
        };
        let event = NewEvent::new(
            key.committee.clone(),
            Kind::Status,
            self.me.clone(),
            status_body(status),
        )
        .with_id(ActionReceipt::event_id(&root.id, phase))
        .in_thread(key.root)
        .with_meta(StatusPayload::META_KEY, json!(status))
        .with_meta(meta::ACTION_RECEIPT, receipt.value());
        for attempt in 0..3u32 {
            match self.api.append(&event).await {
                Ok(_) => return true,
                Err(error) => {
                    tracing::warn!(committee = %key.committee, root = %key.root, phase = phase.wire(), attempt, "action receipt not written: {error:#}");
                    tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt + 1))).await;
                }
            }
        }
        false
    }

    fn message(&self, thread: &A2aThread, event: &Event) -> Message {
        let mut message = Message::user(
            format!("senate:{}:{}", event.committee, event.seq),
            event.body.clone(),
        );
        message.context_id = thread.context_id.clone();
        message.task_id = thread.task_id.clone();
        if thread.task_id.is_none()
            && let Some(last) = &thread.last_task_id
        {
            message.reference_task_ids = vec![last.clone()];
        }
        message.metadata = Some(json!({
            "senate": {
                "committee": event.committee,
                "thread": event.thread.unwrap_or(event.seq),
                "seq": event.seq,
                "kind": event.kind,
                "from": event.from,
                "onBehalfOf": event.on_behalf_of,
            }
        }));
        message
    }

    /// The A2A side of a turn: stream when the agent streams, else send and
    /// poll the task until it settles.
    async fn exchange(
        &self,
        key: &ThreadKey,
        message: Message,
        attribution: &Attribution,
        progress: &mut Progress,
    ) -> anyhow::Result<Outcome> {
        let client = match &self.agent {
            Agent::Text(agent) => {
                return agent.prompt(message.text()).await.map(Outcome::Completed);
            }
            Agent::Remote(client) => client,
        };
        if client.supports_streaming() {
            let mut updates = client.stream(message, Some(attribution)).await?;
            while let Some(update) = updates.next().await {
                if let Some(outcome) = self.absorb(key, update?, progress).await {
                    return Ok(outcome);
                }
            }
        } else {
            let sent = client.send(message, Some(attribution)).await?;
            let update = match sent {
                Sent::Task(task) => Update::Task(task),
                Sent::Message(message) => Update::Message(message),
            };
            if let Some(outcome) = self.absorb(key, update, progress).await {
                return Ok(outcome);
            }
        }
        // The stream ended (or the send returned) with the task still
        // running: follow it by polling.
        let Some(task_id) = progress.task_id.clone() else {
            bail!("the A2A agent ended the exchange with neither a task nor a reply");
        };
        loop {
            tokio::time::sleep(self.config.poll_interval).await;
            let task = client.get_task(&task_id, Some(attribution)).await?;
            if let Some(outcome) = self.absorb(key, Update::Task(task), progress).await {
                return Ok(outcome);
            }
        }
    }

    /// Fold one update into the turn; the outcome once the task settles.
    async fn absorb(
        &self,
        key: &ThreadKey,
        update: Update,
        progress: &mut Progress,
    ) -> Option<Outcome> {
        let (state, text, context) = match update {
            Update::Message(message) => {
                if let Some(context) = &message.context_id {
                    self.adopt_context(key, context);
                }
                return Some(Outcome::Completed(message.text()));
            }
            Update::Artifact(update) => {
                progress.task_id = Some(update.task_id);
                if let Some(context) = &update.context_id {
                    self.adopt_context(key, context);
                }
                progress.artifact(update.artifact, update.append);
                return None;
            }
            Update::Task(task) => {
                progress.task_id = Some(task.id);
                for artifact in task.artifacts {
                    progress.artifact(artifact, false);
                }
                (
                    task.status.state.clone(),
                    task.status.text(),
                    task.context_id,
                )
            }
            Update::Status(update) => {
                progress.task_id = Some(update.task_id);
                (
                    update.status.state.clone(),
                    update.status.text(),
                    update.context_id,
                )
            }
        };
        if let Some(context) = &context {
            self.adopt_context(key, context);
        }
        if state.is_terminal() {
            progress.terminal = Some(state.clone());
        }
        if state.is_terminal() || state.is_interrupted() {
            let artifacts = progress.artifacts_text();
            return Some(match state {
                TaskState::Completed => {
                    Outcome::Completed(non_empty(artifacts).or(text).unwrap_or_default())
                }
                TaskState::InputRequired | TaskState::AuthRequired => {
                    Outcome::NeedsInput(state, text.or(non_empty(artifacts)).unwrap_or_default())
                }
                state => Outcome::Ended(state, text.unwrap_or_default()),
            });
        }
        if let Some(label) = progress.due(&state, text.as_deref()) {
            let mut status = StatusPayload::new(StatusState::Processing);
            status.phase = Some(truncate(&format!("A2A {state}"), 40));
            status.steps = Some(vec![Step {
                id: "a2a".to_owned(),
                label,
                done: false,
            }]);
            self.status(key, status).await;
        }
        None
    }

    fn adopt_context(&self, key: &ThreadKey, context: &str) {
        self.threads.update(key, |t| {
            if t.context_id.as_deref() != Some(context) {
                t.context_id = Some(context.to_owned());
            }
        });
    }

    /// Say in the thread what came of a turn, and remember the task.
    async fn report(
        &self,
        key: &ThreadKey,
        thread: &A2aThread,
        attribution: &Attribution,
        task_id: Option<String>,
        outcome: Outcome,
    ) {
        // A directed follow-up can come from a different senator than the
        // root. Route this turn only; never transfer the thread or an
        // outstanding input/authorization request to another participant.
        let asker = if attribution.event_seq != key.root
            && matches!(attribution.kind, Kind::Question | Kind::Request)
            && thread.task_id.is_none()
            && !matches!(&outcome, Outcome::NeedsInput(..))
        {
            attribution.asker().clone()
        } else {
            thread.asker.clone()
        };
        match outcome {
            Outcome::NeedsInput(state, prompt) => {
                self.threads.update(key, |t| t.task_id = task_id.clone());
                let prompt = if prompt.trim().is_empty() {
                    "The agent needs more input to go on.".to_owned()
                } else {
                    prompt
                };
                let body = match state {
                    TaskState::AuthRequired => format!("The agent needs authorization: {prompt}"),
                    _ => prompt,
                };
                let mut question = NewEvent::new(
                    key.committee.clone(),
                    Kind::Question,
                    self.me.clone(),
                    cap(body),
                )
                .to(asker.clone())
                .in_thread(key.root);
                if let Some(state) = self.state_to_keep(key, false) {
                    question = question.with_meta(A2A_META_KEY, state);
                }
                self.post(question).await;
                let people = self.people();
                if let Some(person) = asker.as_senator().filter(|s| people.is_person(s)) {
                    let mut status = StatusPayload::new(StatusState::Suspended);
                    status.escalated_to = Some(person.name().clone());
                    status.reason = Some("the A2A agent is waiting for input".to_owned());
                    self.status(key, status).await;
                } else {
                    // An agent asked: the question is pushed to it, and
                    // nothing here waits on this senator meanwhile.
                    let mut status = StatusPayload::new(StatusState::Active);
                    status.phase = Some("waiting for input".to_owned());
                    self.status(key, status).await;
                }
                return;
            }
            Outcome::Stopped => {
                if let (Some(task), Agent::Remote(client)) = (&task_id, &self.agent) {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(5),
                        client.cancel_task(task, Some(attribution)),
                    )
                    .await;
                }
                if self.threads.get(key).is_some_and(|t| t.closed) {
                    return;
                }
                let body =
                    "The senator stopped before the agent finished. Ask again once it is back.";
                self.answer(key, &asker, body.to_owned()).await;
                return;
            }
            Outcome::Completed(text) => {
                self.threads.update(key, |t| {
                    t.task_id = None;
                    if task_id.is_some() {
                        t.last_task_id = task_id.clone();
                    }
                });
                let body = if text.trim().is_empty() {
                    "The agent completed the task with no text.".to_owned()
                } else {
                    text
                };
                self.answer(key, &asker, body).await;
            }
            Outcome::Ended(state, text) => {
                self.threads.update(key, |t| {
                    t.task_id = None;
                    if task_id.is_some() {
                        t.last_task_id = task_id.clone();
                    }
                });
                let body = if text.trim().is_empty() {
                    format!("The A2A task {state}.")
                } else {
                    format!("The A2A task {state}: {text}")
                };
                self.answer(key, &asker, body).await;
            }
            Outcome::TimedOut => {
                if let (Some(task), Agent::Remote(client)) = (&task_id, &self.agent) {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(5),
                        client.cancel_task(task, Some(attribution)),
                    )
                    .await;
                }
                self.threads.update(key, |t| t.task_id = None);
                let minutes = self.config.turn_timeout.as_secs().div_ceil(60);
                self.answer(
                    key,
                    &asker,
                    format!(
                        "The agent did not finish within {minutes} min; the task was canceled."
                    ),
                )
                .await;
            }
            Outcome::Busy => {
                self.answer(
                    key,
                    &asker,
                    "The agent is busy and did not take this. Try again in a minute.".to_owned(),
                )
                .await;
            }
            Outcome::Error(error) => {
                self.answer(
                    key,
                    &asker,
                    format!("Could not get an answer from the agent: {error}"),
                )
                .await;
            }
        }
        let mut done = StatusPayload::new(StatusState::Active);
        done.phase = Some("answered".to_owned());
        self.status(key, done).await;
    }

    async fn answer(&self, key: &ThreadKey, asker: &Address, body: String) {
        let mut answer = NewEvent::new(
            key.committee.clone(),
            Kind::Answer,
            self.me.clone(),
            cap(body),
        )
        .to(asker.clone())
        .in_thread(key.root);
        if let Some(state) = self.state_to_keep(key, false) {
            answer = answer.with_meta(A2A_META_KEY, state);
        }
        self.post(answer).await;
    }

    /// The A2A state to store with a status (`on_status`), or with what is
    /// said to the asker: see [`A2aThread::across`].
    fn state_to_keep(&self, key: &ThreadKey, on_status: bool) -> Option<serde_json::Value> {
        if !matches!(self.agent, Agent::Remote(_)) {
            return None;
        }
        let thread = self.threads.get(key)?;
        (thread.across == on_status).then(|| json!(thread.persisted()))
    }

    async fn status(&self, key: &ThreadKey, status: StatusPayload) -> Option<senate_core::EventId> {
        let mut event = NewEvent::new(
            key.committee.clone(),
            Kind::Status,
            self.me.clone(),
            status_body(&status),
        )
        .in_thread(key.root)
        .with_meta(StatusPayload::META_KEY, json!(status));
        if let Some(state) = self.state_to_keep(key, true) {
            event = event.with_meta(A2A_META_KEY, state);
        }
        match self.api.append(&event).await {
            Ok(stored) if stored.id == event.id => Some(stored.id),
            Ok(_) => None,
            Err(error) => {
                // A thread not addressed to this senator takes no status from
                // it; that costs only the card.
                tracing::debug!(committee = %key.committee, root = %key.root, "status not posted: {error:#}");
                None
            }
        }
    }

    async fn post(&self, event: NewEvent) {
        let (committee, thread) = (event.committee.clone(), event.thread);
        if let Err(error) = self.api.append(&event).await {
            tracing::warn!(%committee, ?thread, "could not post in the thread: {error:#}");
        }
    }

    /// Re-verify root and follow-up grant authority right before sending `event` to the
    /// agent, catching revocations and expiries that occurred while queued.
    async fn recheck_delivery(
        &self,
        event: &Event,
        processing: Option<&senate_core::EventId>,
    ) -> bool {
        let auth = if event.thread.is_some() {
            let Some(grant) = senate_core::ExecutionAuthPayload::grant_of(event) else {
                return true;
            };
            Some(grant)
        } else {
            senate_core::ExecutionAuthPayload::of(event)
        };
        if senate_core::is_dispatch(event) {
            let Some(dispatch) = senate_core::BatchDispatch::of(event) else {
                tracing::info!(
                    committee = %event.committee,
                    seq = %event.seq,
                    "batch dispatch missing payload at delivery; skipped"
                );
                return false;
            };
            let query = senate_core::BatchContextQuery {
                plan_root: dispatch.parent_root,
                dispatch: event.seq,
            };
            let mut ctx = match self.api.batch_context(&event.committee, &query).await {
                Ok(ctx) => ctx,
                Err(error) => {
                    tracing::warn!(
                        committee = %event.committee,
                        seq = %event.seq,
                        "could not verify batch context at delivery; skipping execution: {error:#}"
                    );
                    return false;
                }
            };
            // The fresh thread includes this turn's own pre-delivery status.
            // Keep every receipt and every other turn's activity for reconciliation.
            if let Some(id) = processing {
                ctx.dispatch_thread.retain(|e| {
                    &e.id != id
                        || e.kind != Kind::Status
                        || e.from != self.me
                        || e.meta.contains_key(meta::BATCH_RECEIPT)
                });
            }
            if !matches!(
                senate_core::delivery_check(event, &ctx, chrono::Utc::now()),
                senate_core::DeliveryCheck::Deliver(_)
            ) {
                tracing::info!(
                    committee = %event.committee,
                    seq = %event.seq,
                    "batch dispatch refused by delivery_check; skipped"
                );
                return false;
            }
            return true;
        }
        if senate_core::delegation::grant_id(event).is_some() {
            return matches!(self.api.delegation(&event.committee,event.seq).await,
                Ok(Some(permit)) if permit.allows(event,self.senator(),&self.person,chrono::Utc::now()));
        }
        if let Some(auth) = auth {
            // Agent-authored forwards may exercise only their own live proxy.
            if event.thread.is_none()
                && event.from != Address::Speaker
                && !self.people().is_person_address(&event.from)
                && !matches!(&auth.mode, senate_core::ExecutionAuthMode::SecretaryProxy { secretary }
                    if event.from.as_senator() == Some(secretary))
            {
                return false;
            }
            if let senate_core::ExecutionAuthMode::SecretaryProxy { ref secretary } = auth.mode {
                let active = match self.api.me().await {
                    Ok(me) => me.office.as_ref().is_some_and(|o| {
                        o.has_active_execution_proxy(secretary, chrono::Utc::now())
                    }),
                    Err(error) => {
                        tracing::warn!(
                            committee = %event.committee,
                            seq = %event.seq,
                            "could not refresh /v1/me for secretary proxy recheck; skipping execution: {error:#}"
                        );
                        return false;
                    }
                };
                if !active {
                    let root = event.thread.unwrap_or(event.seq);
                    let has_direct_grant = self
                        .api
                        .thread(&event.committee, root)
                        .await
                        .ok()
                        .is_some_and(|events| {
                            events.iter().any(|e| {
                                e.thread == Some(root)
                                    && senate_core::ExecutionAuthPayload::grant_of(e).is_some_and(
                                        |g| {
                                            matches!(g.mode, senate_core::ExecutionAuthMode::Direct)
                                        },
                                    )
                            })
                        });
                    if !has_direct_grant {
                        tracing::info!(
                            committee = %event.committee,
                            seq = %event.seq,
                            %secretary,
                            "secretary execution proxy revoked or expired before turn; skipped"
                        );
                        return false;
                    }
                }
            }
            return true;
        }
        if event.kind == Kind::Request
            && senate_core::standing_order::OrderRunPayload::of(event).is_none()
            && !self.action_of(event).is_some_and(|d| {
                event.from == Address::senior(&d.authorized_by)
                    && self.people().is_person_address(&event.from)
            })
            && !self.is_own_person_direct(event)
            && !(event.from == Address::Speaker && event.on_behalf_of.is_none())
        {
            // A sibling agent is still an agent. Only the owner's own
            // human request or verified relay qualified for the exemption.
            if (event.from != Address::Speaker && event.on_behalf_of.is_some())
                || event
                    .source
                    .as_ref()
                    .is_some_and(|s| s.simulated || s.sender_is_bot)
            {
                return false;
            }
            let page = match self.api.seat_grants(&event.committee).await {
                Ok(page) => page,
                Err(error) => {
                    tracing::warn!(
                        committee = %event.committee,
                        seq = %event.seq,
                        "could not verify seat grants at delivery; skipping execution: {error:#}"
                    );
                    return false;
                }
            };
            if !page.allows_delivery(
                event,
                self.senator(),
                &self.person,
                &self.people(),
                TriagePayload::of(event).as_ref(),
                chrono::Utc::now(),
            ) {
                tracing::info!(
                    committee = %event.committee,
                    seq = %event.seq,
                    "seat grant revoked or expired before turn; skipped"
                );
                return false;
            }
        }
        true
    }
}

/// The terminal receipt a turn's outcome earns, from the A2A task's
/// protocol state alone: `completed` for a task that completed; `failed`
/// for one that failed, was canceled or rejected. A direct message, the
/// agent's text, a timeout, an error or a stop earn none.
fn terminal_phase(outcome: &Outcome, terminal: Option<&TaskState>) -> Option<BatchReceiptPhase> {
    match (outcome, terminal?) {
        (Outcome::Completed(_), TaskState::Completed) => Some(BatchReceiptPhase::Completed),
        (Outcome::Ended(..), TaskState::Failed | TaskState::Canceled | TaskState::Rejected) => {
            Some(BatchReceiptPhase::Failed)
        }
        _ => None,
    }
}

/// What came of a turn.
#[derive(Debug)]
enum Outcome {
    Completed(String),
    NeedsInput(TaskState, String),
    Ended(TaskState, String),
    TimedOut,
    /// The agent is at its limit and accepted nothing.
    Busy,
    Error(String),
    /// Shut down, or the thread was closed.
    Stopped,
}

/// One turn's accumulated task, artifacts and progress reporting.
struct Progress {
    task_id: Option<String>,
    /// The task's terminal protocol state, once it reached one.
    terminal: Option<TaskState>,
    artifacts: Vec<(String, Artifact)>,
    debounce: Duration,
    last: Option<(String, Instant)>,
}

impl Progress {
    fn new(debounce: Duration) -> Self {
        Self {
            task_id: None,
            terminal: None,
            artifacts: Vec::new(),
            debounce,
            last: None,
        }
    }

    fn artifact(&mut self, artifact: Artifact, append: bool) {
        match self
            .artifacts
            .iter_mut()
            .find(|(id, _)| !id.is_empty() && *id == artifact.artifact_id)
        {
            Some((_, have)) if append => have.parts.extend(artifact.parts),
            Some((_, have)) => *have = artifact,
            None => self
                .artifacts
                .push((artifact.artifact_id.clone(), artifact)),
        }
    }

    fn artifacts_text(&self) -> String {
        self.artifacts
            .iter()
            .map(|(_, a)| parts_text(&a.parts))
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// The step label to report now, if one is due: a new label, and not
    /// sooner than the debounce after the last.
    fn due(&mut self, state: &TaskState, text: Option<&str>) -> Option<String> {
        let label = truncate(
            &senate_core::duty::normalize(text.unwrap_or(&format!("The agent is {state}"))),
            senate_core::task::MAX_LABEL_CHARS,
        );
        let now = Instant::now();
        if let Some((last, at)) = &self.last
            && (*last == label || now.duration_since(*at) < self.debounce)
        {
            return None;
        }
        self.last = Some((label.clone(), now));
        Some(label)
    }
}

/// Follow one committee's log until shutdown.
async fn follow(
    inner: Arc<Inner>,
    committee: CommitteeId,
    mut after: Seq,
    shutdown: CancellationToken,
) {
    let mut held: BTreeMap<Seq, (Event, Instant)> = BTreeMap::new();
    let (initial_backoff, max_backoff) = inner.config.stream_backoff;
    let mut backoff = initial_backoff;
    let mut beat = tokio::time::interval(inner.config.heartbeat);
    let tick_period = inner
        .config
        .triage_wait
        .min(Duration::from_secs(1))
        .max(Duration::from_millis(20));
    let mut tick = tokio::time::interval(tick_period);
    let mut saved = after;
    'connect: loop {
        let stream = tokio::select! {
            () = shutdown.cancelled() => break 'connect,
            stream = inner.api.stream(&committee, after, inner.senator()) => stream,
        };
        match stream {
            Ok(mut stream) => {
                if let Some(connection) = &inner.connection {
                    connection.send_replace(Connection::Online);
                }

                let mut deadline = Instant::now() + KEEPALIVE;
                loop {
                    tokio::select! {
                        () = shutdown.cancelled() => break 'connect,
                        _ = beat.tick() => {
                            let safe_after = safe_cursor(after, &held);
                            inner.beat(&committee, after, safe_after, &mut saved).await;
                        }
                        _ = tick.tick() => {
                            release_expired(&inner, &mut held, &shutdown);
                            if Instant::now() >= deadline {
                                tracing::debug!(%committee, "the stream went quiet; reopening");
                                break;
                            }
                        }
                        item = stream.next() => match item {
                            Some(Ok(StreamItem::Ping)) => { backoff = initial_backoff; deadline = Instant::now() + KEEPALIVE; },
                            Some(Ok(StreamItem::Office)) => {
                                backoff = initial_backoff;
                                deadline = Instant::now() + KEEPALIVE;
                                if inner.refresh_office().await {
                                    release_untriaged_questions(&inner, &mut held, &shutdown);
                                }
                            }
                            Some(Ok(StreamItem::Event(event))) => {
                                backoff = initial_backoff;
                                deadline = Instant::now() + KEEPALIVE;
                                if event.seq <= after {
                                    continue;
                                }
                                after = event.seq;
                                inner.observe(*event, &mut held, &shutdown).await;
                            }
                            Some(Err(error)) => {
                                tracing::warn!(%committee, "the stream failed: {error:#}");
                                break;
                            }
                            None => break,
                        },
                    }
                }
            }
            Err(error) => tracing::warn!(%committee, "could not open the stream: {error:#}"),
        }
        if let Some(connection) = &inner.connection {
            connection.send_replace(Connection::Disconnected);
        }
        tokio::select! {
            () = shutdown.cancelled() => break 'connect,
            () = tokio::time::sleep(backoff) => {}
        }
        backoff = backoff.saturating_mul(2).min(max_backoff);
    }
    let safe_after = safe_cursor(after, &held);
    if safe_after > saved
        && let Err(error) = inner
            .api
            .put_cursor(
                &committee,
                api::CURSOR_DELIVERED,
                inner.senator(),
                safe_after,
            )
            .await
    {
        tracing::warn!(%committee, "could not save the cursor: {error:#}");
    }
    if let Err(error) = inner
        .api
        .heartbeat(&committee, &inner.heartbeat(safe_after, true))
        .await
    {
        tracing::warn!(%committee, "could not say the senator left: {error:#}");
    }
}

fn safe_cursor(after: Seq, held: &BTreeMap<Seq, (Event, Instant)>) -> Seq {
    held.keys()
        .next()
        .map_or(after, |first| Seq(first.0.saturating_sub(1)))
}

fn release_untriaged_questions(
    inner: &Arc<Inner>,
    held: &mut BTreeMap<Seq, (Event, Instant)>,
    shutdown: &CancellationToken,
) {
    let questions: Vec<Seq> = held
        .iter()
        .filter(|(_, (event, _))| event.kind == Kind::Question && !senate_core::is_dispatch(event))
        .map(|(seq, _)| *seq)
        .collect();
    for seq in questions {
        if let Some((event, _)) = held.remove(&seq) {
            inner.dispatch(event, shutdown);
        }
    }
}

/// Roots held for triage whose wait is over: questions fall open as `unsure`;
/// batch dispatches and requests drop fail-closed.
fn release_expired(
    inner: &Arc<Inner>,
    held: &mut BTreeMap<Seq, (Event, Instant)>,
    shutdown: &CancellationToken,
) {
    let now = Instant::now();
    let expired: Vec<Seq> = held
        .iter()
        .filter(|(_, (_, until))| *until <= now)
        .map(|(seq, _)| *seq)
        .collect();
    for seq in expired {
        if let Some((event, _)) = held.remove(&seq) {
            if senate_core::is_dispatch(&event) || event.kind == Kind::Request {
                tracing::info!(
                    committee = %event.committee,
                    seq = %event.seq,
                    kind = %event.kind,
                    "triage wait expired without an agent grant; dropping fail-closed"
                );
            } else {
                inner.dispatch(event, shutdown);
            }
        }
    }
}

impl Inner {
    async fn beat(&self, committee: &CommitteeId, after: Seq, safe_after: Seq, saved: &mut Seq) {
        if let Err(error) = self
            .api
            .heartbeat(committee, &self.heartbeat(after, false))
            .await
        {
            tracing::debug!(%committee, "heartbeat failed: {error:#}");
        }
        if safe_after > *saved {
            match self
                .api
                .put_cursor(committee, api::CURSOR_DELIVERED, self.senator(), safe_after)
                .await
            {
                Ok(()) => *saved = safe_after,
                Err(error) => tracing::debug!(%committee, "saving the cursor: {error:#}"),
            }
        }
    }

    /// One event off the stream, in log order.
    async fn observe(
        self: &Arc<Self>,
        mut event: Event,
        held: &mut BTreeMap<Seq, (Event, Instant)>,
        shutdown: &CancellationToken,
    ) {
        let key = ThreadKey {
            committee: event.committee.clone(),
            root: event.thread.unwrap_or(event.seq),
        };
        if event.kind == Kind::Status {
            if let Some(status) = StatusPayload::of(&event)
                && (status.takeover.is_some() || status.state == StatusState::Archived)
            {
                held.remove(&key.root);
                self.close(&key);
            }
            return;
        }
        let people = self.people();
        if let Some(revoke) = senate_core::BatchPlanRevocation::verified(&event, &people) {
            held.retain(|_, (item, _)| {
                !(item.committee == event.committee
                    && senate_core::BatchDispatch::of(item)
                        .is_some_and(|d| d.plan_id == revoke.plan_id))
            });
        }
        if event.from == Address::Speaker
            && let Some(triage) = TriagePayload::of(&event)
        {
            if let Some((mut root, _)) = held.remove(&key.root) {
                root.meta.insert(meta::TRIAGE.into(), triage.value());
                if senate_core::is_dispatch(&root) || root.kind == Kind::Request {
                    match triage.verdict {
                        TriageVerdict::Agent => self.dispatch(root, shutdown),
                        TriageVerdict::NeedsHuman | TriageVerdict::Unsure => {
                            tracing::info!(
                                committee = %key.committee,
                                root = %key.root,
                                verdict = ?triage.verdict,
                                "dispatch/request not granted by triage; dropped"
                            );
                        }
                    }
                } else {
                    match triage.verdict {
                        TriageVerdict::NeedsHuman => {
                            tracing::info!(committee = %key.committee, root = %key.root, "left for a person by triage");
                        }
                        TriageVerdict::Agent | TriageVerdict::Unsure => {
                            self.dispatch(root, shutdown)
                        }
                    }
                }
            }
            if event.thread.is_some() || !matches!(event.kind, Kind::Question | Kind::Request) {
                return;
            }
        }
        // Only a Speaker verdict may release an agent request or name
        // its grant. Inline caller metadata must not suppress the hold.
        if event.kind == Kind::Request && event.thread.is_none() && event.from != Address::Speaker {
            event.meta.remove(meta::TRIAGE);
        }
        if !self.is_for_me(&event).await {
            return;
        }
        if senate_core::is_dispatch(&event) && event.thread.is_none() {
            let until = Instant::now() + self.config.triage_wait;
            held.insert(event.seq, (event, until));
            return;
        }
        if event.thread.is_none() && !self.is_own_person_direct(&event) {
            let triaged = self.triaged.load(std::sync::atomic::Ordering::Relaxed);
            let collaborator_person_request = event.kind == Kind::Request
                && !senate_core::is_dispatch(&event)
                && senate_core::ExecutionAuthPayload::of(&event).is_none()
                && senate_core::standing_order::OrderRunPayload::of(&event).is_none()
                && ActionDispatchPayload::of(&event).is_none()
                && people.is_person_address(author(&event));
            let hold_request = event.kind == Kind::Request
                && (needs_triage(&event, &people) || collaborator_person_request);
            if hold_request || (triaged && needs_triage(&event, &people)) {
                let until = Instant::now() + self.config.triage_wait;
                held.insert(event.seq, (event, until));
                return;
            }
        }
        self.dispatch(event, shutdown);
    }
}

/// Who wrote `event` in the sense that matters for a reply: the party
/// spoken for, else the writer.
fn author(event: &Event) -> &Address {
    event.on_behalf_of.as_ref().unwrap_or(&event.from)
}

fn names_unknown_address(event: &Event) -> bool {
    std::iter::once(&event.from)
        .chain(&event.to)
        .chain(&event.on_behalf_of)
        .any(|a| matches!(a, Address::Other(_)))
}

fn non_empty(text: String) -> Option<String> {
    (!text.trim().is_empty()).then_some(text)
}

/// A task title from the root's first line.
fn title_of(body: &str) -> String {
    let line = body.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    truncate(
        &senate_core::duty::normalize(line),
        senate_core::task::MAX_TITLE_CHARS,
    )
}

fn cap(body: String) -> String {
    if body.chars().count() <= MAX_ANSWER_CHARS {
        return body;
    }
    let mut cut: String = body.chars().take(MAX_ANSWER_CHARS).collect();
    cut.push_str("\n\n[cut: the agent's reply was longer than Senate takes in one message]");
    cut
}

fn status_body(status: &StatusPayload) -> String {
    let mut body = format!("Task {}", status.state.as_str());
    if let Some(phase) = &status.phase {
        body.push_str(&format!(": {phase}"));
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_tasks_terminal_state_ends_an_action() {
        use senate_core::BatchReceiptPhase as Phase;
        let done = || Outcome::Completed("all good".into());
        assert_eq!(
            terminal_phase(&done(), Some(&TaskState::Completed)),
            Some(Phase::Completed)
        );
        // A direct message or a local runtime's text: no task state.
        assert_eq!(terminal_phase(&done(), None), None);
        for state in [TaskState::Failed, TaskState::Canceled, TaskState::Rejected] {
            assert_eq!(
                terminal_phase(&Outcome::Ended(state.clone(), String::new()), Some(&state)),
                Some(Phase::Failed),
                "{state}"
            );
        }
        // Never on a timeout, an error, a stop or a wait for input, whatever
        // the last state seen.
        for outcome in [
            Outcome::TimedOut,
            Outcome::Busy,
            Outcome::Error("connection reset".into()),
            Outcome::Stopped,
            Outcome::NeedsInput(TaskState::InputRequired, "name?".into()),
        ] {
            assert_eq!(
                terminal_phase(&outcome, Some(&TaskState::Completed)),
                None,
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn progress_debounces_and_dedupes() {
        let mut p = Progress::new(Duration::from_secs(3600));
        assert_eq!(
            p.due(&TaskState::Working, Some("reading")),
            Some("reading".to_owned())
        );
        assert_eq!(p.due(&TaskState::Working, Some("reading")), None);
        assert_eq!(p.due(&TaskState::Working, Some("writing")), None);
        let mut p = Progress::new(Duration::ZERO);
        assert!(p.due(&TaskState::Working, None).is_some());
        assert_eq!(p.due(&TaskState::Working, None), None);
        assert!(p.due(&TaskState::Working, Some("next")).is_some());
    }

    #[test]
    fn artifacts_append_by_id() {
        let mut p = Progress::new(Duration::ZERO);
        let chunk = |id: &str, text: &str| Artifact {
            artifact_id: id.into(),
            parts: vec![crate::protocol::Part::text(text)],
            ..Artifact::default()
        };
        p.artifact(chunk("a", "one"), false);
        p.artifact(chunk("a", "two"), true);
        p.artifact(chunk("b", "three"), false);
        p.artifact(chunk("b", "four"), false);
        assert_eq!(p.artifacts_text(), "one\n\ntwo\n\nfour");
    }

    #[test]
    fn titles_and_caps() {
        assert_eq!(title_of("\n  Plan a  route\nmore"), "Plan a route");
        let long = "x".repeat(MAX_ANSWER_CHARS + 5);
        assert!(cap(long).ends_with("one message]"));
    }

    struct MockSenate {
        me: Mutex<senate_core::api::Me>,
        fail_me: Mutex<bool>,
        checked_me: tokio::sync::Notify,
        processing: Mutex<Option<mpsc::UnboundedSender<Seq>>>,
        resume: tokio::sync::Notify,
        events: Mutex<Vec<Event>>,
        cursors: Mutex<Vec<Seq>>,
        batch_ctx: Mutex<Option<senate_core::BatchContext>>,
        permit_read: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        delegation: Mutex<Option<senate_core::DelegationPermit>>,
        seat_grants: Mutex<senate_core::SeatGrantsPage>,
        stream_rx: Mutex<Option<mpsc::UnboundedReceiver<StreamItem>>>,
    }

    impl MockSenate {
        fn new(triaged: bool) -> (Arc<Self>, mpsc::UnboundedSender<StreamItem>) {
            let (tx, rx) = mpsc::unbounded_channel();
            let committee: CommitteeId = "refund-v2".parse().unwrap();
            let me: senate_core::api::Me = serde_json::from_value(json!({
                "person": "alice",
                "senate": "acme",
                "epoch": "ep-1",
                "people": ["alice", "bob"],
                "triaged": triaged,
            }))
            .unwrap();
            let page: senate_core::SeatGrantsPage = serde_json::from_value(json!({
                "committee": committee,
                "head": 0,
                "grants": [],
            }))
            .unwrap();
            (
                Arc::new(Self {
                    me: Mutex::new(me),
                    fail_me: Mutex::new(false),
                    checked_me: tokio::sync::Notify::new(),
                    processing: Mutex::new(None),
                    resume: tokio::sync::Notify::new(),
                    events: Mutex::new(Vec::new()),
                    cursors: Mutex::new(Vec::new()),
                    batch_ctx: Mutex::new(None),
                    permit_read: Mutex::new(None),
                    delegation: Mutex::new(None),
                    seat_grants: Mutex::new(page),
                    stream_rx: Mutex::new(Some(rx)),
                }),
                tx,
            )
        }
    }

    #[async_trait::async_trait]
    impl SenateApi for MockSenate {
        async fn me(&self) -> anyhow::Result<senate_core::api::Me> {
            self.checked_me.notify_one();
            anyhow::ensure!(!*lock(&self.fail_me), "office unavailable");
            Ok(lock(&self.me).clone())
        }

        async fn append(&self, event: &NewEvent) -> anyhow::Result<Event> {
            let gate = lock(&self.processing).clone();
            if let Some(tx) = gate
                && event.kind == Kind::Status
                && event.meta[StatusPayload::META_KEY]["state"] == json!(StatusState::Processing)
            {
                tx.send(event.thread.unwrap()).unwrap();
                self.resume.notified().await;
            }
            let mut log = lock(&self.events);
            let seq = Seq(log.len() as u64 + 100);
            let stored = event.clone().into_event(seq, chrono::Utc::now());
            log.push(stored.clone());
            Ok(stored)
        }

        async fn event(&self, _: &CommitteeId, seq: Seq) -> anyhow::Result<Option<Event>> {
            Ok(lock(&self.events).iter().find(|e| e.seq == seq).cloned())
        }

        async fn thread(&self, _: &CommitteeId, root: Seq) -> anyhow::Result<Vec<Event>> {
            Ok(lock(&self.events)
                .iter()
                .filter(|e| e.seq == root || e.thread == Some(root))
                .cloned()
                .collect())
        }

        async fn heartbeat(&self, _: &CommitteeId, _: &Heartbeat) -> anyhow::Result<()> {
            Ok(())
        }

        async fn presence(&self, committee: &CommitteeId) -> anyhow::Result<api::PresencePage> {
            Ok(serde_json::from_value(json!({
                "committee": committee,
                "head": 0,
                "agents": [],
            }))
            .unwrap())
        }

        async fn cursor(&self, _: &CommitteeId, _: &str, _: &SenatorName) -> anyhow::Result<Seq> {
            Ok(lock(&self.cursors).last().copied().unwrap_or(Seq::ZERO))
        }

        async fn put_cursor(
            &self,
            _: &CommitteeId,
            name: &str,
            _: &SenatorName,
            seq: Seq,
        ) -> anyhow::Result<()> {
            if name == api::CURSOR_DELIVERED {
                lock(&self.cursors).push(seq);
            }
            Ok(())
        }

        async fn stream(
            &self,
            _: &CommitteeId,
            _: Seq,
            _: &SenatorName,
        ) -> anyhow::Result<crate::senate::SenateStream> {
            let rx = lock(&self.stream_rx)
                .take()
                .ok_or_else(|| anyhow::anyhow!("stream already consumed"))?;
            Ok(futures::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (Ok(item), rx))
            })
            .boxed())
        }

        async fn batch_context(
            &self,
            committee: &CommitteeId,
            query: &senate_core::BatchContextQuery,
        ) -> anyhow::Result<senate_core::BatchContext> {
            let mut ctx = lock(&self.batch_ctx)
                .clone()
                .ok_or_else(|| anyhow::anyhow!("no batch_context mocked"))?;
            ctx.dispatch_thread
                .extend(self.thread(committee, query.dispatch).await?);
            Ok(ctx)
        }

        async fn delegation(
            &self,
            _: &CommitteeId,
            _: Seq,
        ) -> anyhow::Result<Option<senate_core::DelegationPermit>> {
            let permit = lock(&self.delegation).clone();
            let gate = lock(&self.permit_read).take();
            if let Some(read) = gate {
                read.send(()).unwrap();
                self.resume.notified().await;
            }
            Ok(permit)
        }

        async fn seat_grants(
            &self,
            _: &CommitteeId,
        ) -> anyhow::Result<senate_core::SeatGrantsPage> {
            Ok(lock(&self.seat_grants).clone())
        }
    }

    struct RecordingAgent {
        prompts: Mutex<Vec<String>>,
        gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    }

    #[async_trait::async_trait]
    impl TextAgent for RecordingAgent {
        async fn prompt(&self, text: String) -> anyhow::Result<String> {
            let first = {
                let mut prompts = lock(&self.prompts);
                prompts.push(text.clone());
                prompts.len() == 1
            };
            if first && let Some((entered, release)) = &self.gate {
                entered.notify_one();
                release.notified().await;
            }
            Ok(format!("done: {text}"))
        }
    }

    fn batch_dispatch_event(
        committee: &CommitteeId,
        to: &SenatorName,
        seq: u64,
        plan_id: &senate_core::EventId,
        parent_root: Seq,
        body: &str,
    ) -> Event {
        let dispatch = senate_core::BatchDispatch {
            plan_id: plan_id.clone(),
            parent_root,
            batch_id: "b1".into(),
            action: senate_core::BatchAction::Test,
            repo: "oops-rs/senate".into(),
            base_sha: "0a6e8a10c0ffee0a6e8a10c0ffee0a6e8a10c0ff".into(),
        };
        NewEvent::new(
            committee.clone(),
            Kind::Request,
            Address::senator(&"caller-agent".parse().unwrap()),
            body,
        )
        .to(Address::senator(to))
        .with_id(dispatch.event_id())
        .with_meta(meta::BATCH_DISPATCH, dispatch.value())
        .into_event(Seq(seq), chrono::Utc::now())
    }

    fn triage_note(
        committee: &CommitteeId,
        seq: u64,
        root: Seq,
        verdict: TriageVerdict,
        rule: Option<&str>,
    ) -> Event {
        let triage = TriagePayload {
            seat_grants: None,
            verdict,
            p_needs_human: 0.0,
            p_agent: 1.0,
            p_unsure: 0.0,
            rule: rule.map(str::to_owned),
            reason: None,
        };
        NewEvent::new(committee.clone(), Kind::Note, Address::Speaker, "triage")
            .in_thread(root)
            .with_meta(meta::TRIAGE, triage.value())
            .into_event(Seq(seq), chrono::Utc::now())
    }

    fn batch_context(
        committee: &CommitteeId,
        seat_name: &SenatorName,
        plan_id: &senate_core::EventId,
    ) -> (senate_core::BatchContext, Event) {
        let plan = senate_core::BatchPlan {
            plan_id: plan_id.clone(),
            committee: committee.clone(),
            parent_root: Seq(90),
            evaluation_id: None,
            repo: "oops-rs/senate".into(),
            base_sha: "0a6e8a10c0ffee0a6e8a10c0ffee0a6e8a10c0ff".into(),
            authorized_by: "alice".parse().unwrap(),
            authorized_caller: "caller-agent".parse().unwrap(),
            execution_seat: seat_name.clone(),
            allowed_batches: vec!["b1".into()],
            allowed_actions: vec![senate_core::BatchAction::Test],
            expires_at: chrono::Utc::now() + chrono::TimeDelta::hours(1),
        };
        let plan_root_ev = NewEvent::new(
            committee.clone(),
            Kind::Question,
            Address::senator(&"alice".parse().unwrap()),
            "plan thread",
        )
        .into_event(Seq(90), chrono::Utc::now());
        let grant_ev = NewEvent::new(
            committee.clone(),
            Kind::Note,
            Address::senator(&"alice".parse().unwrap()),
            "grant",
        )
        .in_thread(Seq(90))
        .with_id(plan_id.clone())
        .with_meta(meta::BATCH_PLAN, plan.value())
        .into_event(Seq(91), chrono::Utc::now());
        let revoke = senate_core::BatchPlanRevocation {
            plan_id: plan_id.clone(),
            revoked_by: "alice".parse().unwrap(),
            reason: Some("stop".into()),
        };
        let revoke_ev = NewEvent::new(
            committee.clone(),
            Kind::Note,
            Address::senator(&"alice".parse().unwrap()),
            "revoke",
        )
        .in_thread(Seq(90))
        .with_meta(meta::BATCH_PLAN_REVOKE, revoke.value())
        .into_event(Seq(92), chrono::Utc::now());
        let ctx = senate_core::BatchContext {
            people: People::new(["alice".parse().unwrap(), "bob".parse().unwrap()]),
            agents: [seat_name.clone(), "caller-agent".parse().unwrap()]
                .into_iter()
                .collect(),
            plan_thread: vec![plan_root_ev, grant_ev],
            dispatch_thread: Vec::new(),
        };
        (ctx, revoke_ev)
    }

    async fn gated_turn(
        api: &Arc<MockSenate>,
        event: Event,
        action_now: impl Fn() -> chrono::DateTime<chrono::Utc>,
        during: impl FnOnce(),
    ) -> Vec<String> {
        let seat = event.to[0].as_senator().unwrap().clone();
        let config = SeatConfig::new(seat, vec![event.committee.clone()]);
        let agent = Arc::new(RecordingAgent {
            prompts: Mutex::new(Vec::new()),
            gate: None,
        });
        let inner = A2aSenator::with_text_agent(api.clone(), agent.clone(), config)
            .into_inner(api.me().await.unwrap());
        let key = ThreadKey {
            committee: event.committee.clone(),
            root: event.seq,
        };
        lock(&inner.threads.0).insert(key.clone(), A2aThread::new(&event));
        let (tx, mut rx) = mpsc::unbounded_channel();
        *lock(&api.processing) = Some(tx);
        let cancel = CancellationToken::new();
        let gate = async {
            assert_eq!(rx.recv().await, Some(key.root));
            during();
            api.resume.notify_one();
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(inner.turn(&key, event, &cancel, action_now), gate);
        })
        .await
        .unwrap();
        lock(&agent.prompts).clone()
    }

    #[tokio::test]
    async fn action_expiry_during_started_receipt_stops_exchange() {
        let committee = "refund-v2".parse().unwrap();
        let start = chrono::Utc::now();
        let expiry = start + chrono::TimeDelta::minutes(1);
        let dispatch = ActionDispatchPayload {
            proposal: Seq(1),
            proposal_id: senate_core::EventId::new(),
            revision: senate_core::EventId::new(),
            authorized_by: "alice".parse().unwrap(),
            spec: senate_core::ActionSpec {
                seat: "a2a-runner".parse().unwrap(),
                action: "review".parse().unwrap(),
                params: BTreeMap::new(),
                commit_sha: None,
                expires_at: Some(expiry),
            },
        };
        let event = dispatch.event(committee).into_event(Seq(2), start);
        for expire in [false, true] {
            let (api, _) = MockSenate::new(false);
            let now = std::cell::Cell::new(start);
            let prompts = gated_turn(
                &api,
                event.clone(),
                || now.get(),
                || {
                    if expire {
                        now.set(expiry);
                    }
                },
            )
            .await;
            assert_eq!(prompts.len(), usize::from(!expire));
            assert_eq!(
                lock(&api.events)
                    .iter()
                    .filter_map(ActionReceipt::of)
                    .map(|r| r.phase)
                    .collect::<Vec<_>>(),
                [BatchReceiptPhase::Started]
            );
        }
    }

    #[tokio::test]
    async fn batch_rechecks_plan_and_other_activity_during_processing() {
        let committee: CommitteeId = "refund-v2".parse().unwrap();
        let seat: SenatorName = "a2a-runner".parse().unwrap();
        let id = senate_core::EventId::new();
        let event = batch_dispatch_event(&committee, &seat, 93, &id, Seq(90), "batch");
        let (ctx, revoke) = batch_context(&committee, &seat, &id);
        #[derive(Debug, Clone, Copy)]
        enum Change {
            Revoke,
            OtherStatus,
            Receipt,
            Unchanged,
        }
        for change in [
            Change::Revoke,
            Change::OtherStatus,
            Change::Receipt,
            Change::Unchanged,
        ] {
            let (api, _) = MockSenate::new(false);
            *lock(&api.batch_ctx) = Some(ctx.clone());
            let prompts = gated_turn(&api, event.clone(), chrono::Utc::now, || match change {
                Change::Revoke => lock(&api.batch_ctx)
                    .as_mut()
                    .unwrap()
                    .plan_thread
                    .push(revoke.clone()),
                Change::OtherStatus | Change::Receipt => {
                    let mut other = NewEvent::new(
                        committee.clone(),
                        Kind::Status,
                        Address::senator(&seat),
                        "prior",
                    )
                    .in_thread(event.seq)
                    .with_meta(
                        StatusPayload::META_KEY,
                        json!(StatusPayload::new(StatusState::Processing)),
                    );
                    if matches!(change, Change::Receipt) {
                        other.meta.remove(StatusPayload::META_KEY);
                        other.meta.insert(meta::BATCH_RECEIPT.into(), json!({}));
                    }
                    lock(&api.events).push(other.into_event(Seq(94), chrono::Utc::now()));
                }
                Change::Unchanged => {}
            })
            .await;
            assert_eq!(
                prompts.len(),
                usize::from(matches!(change, Change::Unchanged)),
                "{change:?}"
            );
        }
    }

    #[tokio::test]
    async fn batch_dispatch_fails_closed_on_timeout_and_on_revoked_plan() {
        let committee: CommitteeId = "refund-v2".parse().unwrap();
        let seat_name: SenatorName = "a2a-runner".parse().unwrap();
        let (api, tx) = MockSenate::new(false);
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let agent = Arc::new(RecordingAgent {
            prompts: Mutex::new(Vec::new()),
            gate: Some((entered.clone(), release.clone())),
        });
        let mut config = SeatConfig::new(seat_name.clone(), vec![committee.clone()]);
        config.triage_wait = Duration::from_millis(50);
        config.max_concurrent_turns = 1;
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(
            A2aSenator::with_text_agent(api.clone(), agent.clone(), config).run(shutdown.clone()),
        );

        // 1. BatchDispatch without a TriagePayload expires fail-closed even when triaged == false.
        let plan_id = senate_core::EventId::new();
        tx.send(StreamItem::Event(Box::new(batch_dispatch_event(
            &committee,
            &seat_name,
            1,
            &plan_id,
            Seq(90),
            "ungranted-batch",
        ))))
        .unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;

        // 2. Hold the single turn slot busy with an ordinary question.
        let blocker = NewEvent::new(
            committee.clone(),
            Kind::Question,
            Address::senator(&"bob".parse().unwrap()),
            "hold-slot",
        )
        .to(Address::senator(&seat_name))
        .into_event(Seq(2), chrono::Utc::now());
        tx.send(StreamItem::Event(Box::new(blocker))).unwrap();
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();

        // 3. Grant a BatchDispatch via TriagePayload(Agent), then revoke its BatchPlan before turn() runs.
        let (mut ctx, revoke) = batch_context(&committee, &seat_name, &plan_id);
        ctx.plan_thread.push(revoke);
        *lock(&api.batch_ctx) = Some(ctx);

        tx.send(StreamItem::Event(Box::new(batch_dispatch_event(
            &committee,
            &seat_name,
            3,
            &plan_id,
            Seq(90),
            "revoked-batch",
        ))))
        .unwrap();
        tx.send(StreamItem::Event(Box::new(triage_note(
            &committee,
            4,
            Seq(3),
            TriageVerdict::Agent,
            Some(senate_core::RULE_BATCH_PLAN),
        ))))
        .unwrap();
        let marker = NewEvent::new(
            committee.clone(),
            Kind::Question,
            Address::senator(&"bob".parse().unwrap()),
            "marker-after-batches",
        )
        .to(Address::senator(&seat_name))
        .into_event(Seq(5), chrono::Utc::now());
        tx.send(StreamItem::Event(Box::new(marker))).unwrap();

        tokio::time::sleep(Duration::from_millis(30)).await;
        release.notify_one();

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if lock(&agent.prompts)
                .iter()
                .any(|p| p == "marker-after-batches")
            {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for marker");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            *lock(&agent.prompts),
            vec!["hold-slot".to_owned(), "marker-after-batches".to_owned()]
        );

        shutdown.cancel();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn office_sse_updates_triaged_and_releases_only_held_questions_preserving_safe_cursor() {
        let committee: CommitteeId = "refund-v2".parse().unwrap();
        let seat_name: SenatorName = "a2a-runner".parse().unwrap();
        let (api, tx) = MockSenate::new(true);
        let agent = Arc::new(RecordingAgent {
            prompts: Mutex::new(Vec::new()),
            gate: None,
        });
        let mut config = SeatConfig::new(seat_name.clone(), vec![committee.clone()]);
        config.heartbeat = Duration::from_millis(25);
        config.triage_wait = Duration::from_secs(30);
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(
            A2aSenator::with_text_agent(api.clone(), agent.clone(), config).run(shutdown.clone()),
        );

        // Seq 1: ambient note moves safe cursor to 1.
        let note = NewEvent::new(
            committee.clone(),
            Kind::Note,
            Address::senator(&"bob".parse().unwrap()),
            "chatter",
        )
        .into_event(Seq(1), chrono::Utc::now());
        tx.send(StreamItem::Event(Box::new(note))).unwrap();

        // Seq 2: peer agent's question (held while triaged == true).
        let peer_q = NewEvent::new(
            committee.clone(),
            Kind::Question,
            Address::senator(&"peer-agent".parse().unwrap()),
            "held-question",
        )
        .to(Address::senator(&seat_name))
        .into_event(Seq(2), chrono::Utc::now());
        tx.send(StreamItem::Event(Box::new(peer_q))).unwrap();

        // Seq 3: BatchDispatch (held).
        let plan_id = senate_core::EventId::new();
        tx.send(StreamItem::Event(Box::new(batch_dispatch_event(
            &committee,
            &seat_name,
            3,
            &plan_id,
            Seq(90),
            "held-dispatch",
        ))))
        .unwrap();

        // Seq 4: collaborator request (held).
        let peer_req = NewEvent::new(
            committee.clone(),
            Kind::Request,
            Address::senator(&"bob".parse().unwrap()),
            "held-request",
        )
        .to(Address::senator(&seat_name))
        .into_event(Seq(4), chrono::Utc::now());
        tx.send(StreamItem::Event(Box::new(peer_req))).unwrap();

        // Wait past multiple heartbeat ticks: nothing dispatched yet, and
        // CURSOR_DELIVERED must NOT advance past Seq(1) while Seq(2..=4) are held!
        tokio::time::sleep(Duration::from_millis(90)).await;
        assert!(lock(&agent.prompts).is_empty());
        assert!(
            lock(&api.cursors).iter().all(|c| *c <= Seq(1)),
            "cursor advanced past held items: {:?}",
            *lock(&api.cursors)
        );

        // Flip triaged true -> false and emit StreamItem::Office:
        // Seq 2 (Question) releases immediately, while Seq 3 (BatchDispatch) and
        // Seq 4 (Request) remain held, keeping safe cursor at Seq(2)!
        lock(&api.me).triaged = false;
        tx.send(StreamItem::Office).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if !lock(&agent.prompts).is_empty() {
                break;
            }
            assert!(Instant::now() < deadline, "held question was not released");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(70)).await;
        assert_eq!(*lock(&agent.prompts), vec!["held-question".to_owned()]);
        assert!(
            lock(&api.cursors).iter().all(|c| *c <= Seq(2)),
            "cursor advanced past held dispatch/request: {:?}",
            *lock(&api.cursors)
        );

        // Shutdown also respects safe_cursor (never saving Seq(4) over held Seq(3)).
        shutdown.cancel();
        handle.await.unwrap().unwrap();
        assert_eq!(lock(&api.cursors).last().copied(), Some(Seq(2)));
    }

    fn seat_grant(committee: &CommitteeId, seat: &SenatorName) -> senate_core::SeatGrantRecord {
        senate_core::SeatGrantRecord {
            grant_id: senate_core::EventId::new(),
            seq: Seq(1),
            issued_at: chrono::Utc::now(),
            grant: senate_core::SeatGrant {
                committee: committee.clone(),
                target_seat: seat.clone(),
                granted_by: "alice".parse().unwrap(),
                grantee: "bob".parse().unwrap(),
                include_their_agents: false,
                expires_at: None,
                note: None,
            },
            revoked: None,
        }
    }

    #[tokio::test]
    async fn direct_agents_need_speaker_triage_and_matching_grant() {
        let committee: CommitteeId = "refund-v2".parse().unwrap();
        let seat: SenatorName = "a2a-runner".parse().unwrap();
        let (api, _) = MockSenate::new(false);
        let mut me = api.me().await.unwrap();
        me.agents.push("sibling".parse().unwrap());
        let agent = Arc::new(RecordingAgent {
            prompts: Mutex::new(Vec::new()),
            gate: None,
        });
        let config = SeatConfig::new(seat.clone(), vec![committee.clone()]);
        let inner = A2aSenator::with_text_agent(api.clone(), agent.clone(), config).into_inner(me);
        let mut record = seat_grant(&committee, &seat);
        record.grant.include_their_agents = true;
        let mut matched = senate_core::MatchedSeatGrant {
            grant_id: record.grant_id.clone(),
            target_seat: seat.clone(),
            granted_by: record.grant.granted_by.clone(),
            grantee: record.grant.grantee.clone(),
        };
        lock(&api.seat_grants).grants.push(record);
        let grant = senate_core::seat_grant_triage(&[matched.clone()], senate_core::Locale::En);
        matched.grant_id = senate_core::EventId::new();
        let wrong = senate_core::seat_grant_triage(&[matched], senate_core::Locale::En);
        let sender = |name: &str| Address::senator(&name.parse().unwrap());
        let request = |seq, from, body: &'static str| {
            NewEvent::new(committee.clone(), Kind::Request, from, body)
                .to(Address::senator(&seat))
                .into_event(Seq(seq), chrono::Utc::now())
        };
        let verdict = |seq, rule| {
            triage_note(
                &committee,
                seq,
                Seq(seq - 1),
                TriageVerdict::Agent,
                Some(rule),
            )
        };
        let mut forged = request(1, sender("sibling"), "inline grant");
        forged.meta.insert(meta::TRIAGE.into(), grant.value());
        let mut forged_auth = request(14, sender("sibling"), "inline authorization");
        forged_auth.meta.insert(
            meta::EXECUTION_AUTH.into(),
            senate_core::ExecutionAuthPayload {
                authorized_by: "alice".parse().unwrap(),
                mode: senate_core::ExecutionAuthMode::Direct,
                note: None,
                target_event_id: None,
            }
            .value(),
        );
        let mut wrong_note = verdict(5, senate_core::RULE_SEAT_GRANT);
        wrong_note.meta.insert(meta::TRIAGE.into(), wrong.value());
        let mut valid_note = verdict(7, senate_core::RULE_SEAT_GRANT);
        valid_note.meta.insert(meta::TRIAGE.into(), grant.value());
        let mut relay = request(9, Address::Speaker, "relay");
        relay.on_behalf_of = Some(sender("alice"));
        relay.meta.insert(meta::ACTED_BY.into(), json!("desk-sec"));
        relay.source =
            Some(serde_json::from_value(json!({"platform":"test","group_id":"group"})).unwrap());
        let mut simulated = relay.clone();
        simulated.seq = Seq(10);
        simulated.id = senate_core::EventId::new();
        simulated.source.as_mut().unwrap().simulated = true;
        let mut held = BTreeMap::new();
        let shutdown = CancellationToken::new();
        for event in [
            forged,
            request(2, sender("sibling"), "sibling"),
            verdict(3, senate_core::RULE_SEAT_GRANT),
            request(4, sender("external"), "wrong grant"),
            wrong_note,
            request(6, sender("external"), "verified grant"),
            valid_note,
            request(8, sender("alice"), "human"),
            relay,
            simulated,
            verdict(11, senate_core::RULE_OWN_AGENT),
            request(12, sender("external"), "not a human caller"),
            verdict(13, senate_core::RULE_OWN_AGENT),
            forged_auth,
        ] {
            inner.observe(event, &mut held, &shutdown).await;
        }
        // Close the job channels and drain every dispatched turn without cancellation.
        lock(&inner.workers).clear();
        let mut tasks = std::mem::take(&mut *lock(&inner.tasks));
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }
        let mut prompts = lock(&agent.prompts).clone();
        prompts.sort();
        assert_eq!(prompts, ["human", "relay", "verified grant"]);
        assert!(held.contains_key(&Seq(1)));
    }

    fn delivery_events(committee: &CommitteeId, seat_name: &SenatorName) -> [Event; 6] {
        let collab_req = NewEvent::new(
            committee.clone(),
            Kind::Request,
            Address::senator(&"bob".parse().unwrap()),
            "seat-grant-work",
        )
        .to(Address::senator(seat_name))
        .into_event(Seq(2), chrono::Utc::now());
        let triage = triage_note(
            committee,
            3,
            Seq(2),
            TriageVerdict::Agent,
            Some(senate_core::RULE_SEAT_GRANT),
        );

        let proxy_auth = senate_core::ExecutionAuthPayload {
            authorized_by: "alice".parse().unwrap(),
            mode: senate_core::ExecutionAuthMode::SecretaryProxy {
                secretary: "desk-sec".parse().unwrap(),
            },
            note: None,
            target_event_id: None,
        };
        let proxy_req = NewEvent::new(
            committee.clone(),
            Kind::Request,
            Address::Speaker,
            "proxy-work",
        )
        .to(Address::senator(seat_name))
        .with_meta(meta::EXECUTION_AUTH, proxy_auth.value())
        .into_event(Seq(4), chrono::Utc::now());

        let root = NewEvent::new(
            committee.clone(),
            Kind::Request,
            Address::Speaker,
            "forwarded",
        )
        .to(Address::senator(seat_name))
        .into_event(Seq(5), chrono::Utc::now());
        let grant = senate_core::ExecutionAuthPayload {
            target_event_id: Some(root.id.clone()),
            ..proxy_auth
        };
        let note = NewEvent::new(
            committee.clone(),
            Kind::Note,
            Address::Speaker,
            "proxy-grant",
        )
        .in_thread(root.seq)
        .to(Address::senator(seat_name))
        .with_meta(meta::EXECUTION_AUTH, grant.value())
        .into_event(Seq(6), chrono::Utc::now());
        let marker = NewEvent::new(
            committee.clone(),
            Kind::Question,
            Address::senator(&"bob".parse().unwrap()),
            "after-revocations",
        )
        .to(Address::senator(seat_name))
        .into_event(Seq(7), chrono::Utc::now());
        [collab_req, triage, proxy_req, root, note, marker]
    }

    fn grant_proxy(api: &MockSenate) {
        lock(&api.me).office = Some(senate_core::Office {
            speaker: senate_core::SenatorId::here("alice".parse().unwrap()),
            kind: senate_core::SenatorKind::Person,
            desk: vec!["desk-sec".parse().unwrap()],
            execution_proxies: vec![senate_core::ExecutionProxyGrant {
                secretary: "desk-sec".parse().unwrap(),
                expires_at: None,
            }],
            built_in: None,
        });
    }

    #[derive(Clone, Copy)]
    enum Moment {
        Live,
        Queued,
        Processing,
        FinalRead,
    }

    #[derive(Clone, Copy)]
    enum Delivery {
        Personal,
        Delegated,
        SeatGrant,
        ProxyRoot,
        ProxyFollowUp,
    }

    #[tokio::test]
    async fn delegation_during_processing_status() {
        for case in [Delivery::Personal, Delivery::Delegated] {
            check_status_race(case).await;
            for moment in [Moment::Queued, Moment::FinalRead] {
                tokio::time::timeout(Duration::from_secs(2), run_status_race(case, moment))
                    .await
                    .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn seat_grant_during_processing_status() {
        check_status_race(Delivery::SeatGrant).await;
    }

    #[tokio::test]
    async fn proxy_root_during_processing_status() {
        check_status_race(Delivery::ProxyRoot).await;
    }

    #[tokio::test]
    async fn proxy_follow_up_during_processing_status() {
        check_status_race(Delivery::ProxyFollowUp).await;
    }

    async fn check_status_race(case: Delivery) {
        for moment in [Moment::Live, Moment::Processing] {
            tokio::time::timeout(Duration::from_secs(2), run_status_race(case, moment))
                .await
                .unwrap();
        }
    }

    async fn run_status_race(case: Delivery, moment: Moment) {
        let committee: CommitteeId = "refund-v2".parse().unwrap();
        let seat: SenatorName = "a2a-runner".parse().unwrap();
        let (api, tx) = MockSenate::new(false);
        grant_proxy(&api);
        lock(&api.seat_grants)
            .grants
            .push(seat_grant(&committee, &seat));
        let (statuses, mut entered) = mpsc::unbounded_channel();
        *lock(&api.processing) = Some(statuses);
        let agent = Arc::new(RecordingAgent {
            prompts: Mutex::new(Vec::new()),
            gate: None,
        });
        let mut config = SeatConfig::new(seat.clone(), vec![committee.clone()]);
        config.max_concurrent_turns = 1;
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(
            A2aSenator::with_text_agent(api.clone(), agent.clone(), config).run(shutdown.clone()),
        );
        let [collab, triage, proxy, prior, note, marker] = delivery_events(&committee, &seat);
        let send = |event| tx.send(StreamItem::Event(Box::new(event))).unwrap();
        let event = match case {
            Delivery::Personal | Delivery::Delegated => {
                let mut event = collab;
                let personal = matches!(case, Delivery::Personal);
                let grant_id = if personal {
                    event.meta.insert(meta::DELEGATION_BUDGET.into(), json!({"limit":1,"expires_at":chrono::Utc::now()+chrono::Duration::hours(1)}));
                    event.id.clone()
                } else {
                    senate_core::EventId::new()
                };
                event.from = Address::senator(&"lead".parse().unwrap());
                let auth = senate_core::ExecutionAuthPayload {
                    authorized_by: "alice".parse().unwrap(),
                    target_event_id: None,
                    note: None,
                    mode: if personal {
                        senate_core::ExecutionAuthMode::PersonalSecretary {
                            secretary: "lead".parse().unwrap(),
                            grant_id: senate_core::EventId::new(),
                            slot: 0,
                        }
                    } else {
                        senate_core::ExecutionAuthMode::Delegated {
                            parent: Seq(1),
                            grant_id: grant_id.clone(),
                            command_id: senate_core::EventId::new(),
                            slot: 0,
                            worker: seat.clone(),
                        }
                    },
                };
                event.meta.insert(meta::EXECUTION_AUTH.into(), auth.value());
                *lock(&api.delegation) = Some(
                    serde_json::from_value::<senate_core::DelegationPermit>(serde_json::json!({
                        "event_id": event.id.clone(),
                        "grant_id": grant_id,
                        "seat": seat.clone(),
                        "owner": auth.authorized_by,
                        "expires_at": chrono::Utc::now() + chrono::Duration::hours(1)
                    }))
                    .expect("valid fixture"),
                );
                event
            }
            Delivery::SeatGrant => collab,
            Delivery::ProxyRoot => proxy,
            Delivery::ProxyFollowUp => {
                lock(&api.events).push(prior);
                note
            }
        };
        let root = event.thread.unwrap_or(event.seq);
        let expected = event.body.clone();
        if matches!(moment, Moment::Queued) {
            *lock(&api.delegation) = None;
        }
        send(event);
        if matches!(case, Delivery::SeatGrant) {
            send(triage);
        }
        if !matches!(moment, Moment::Queued) {
            assert_eq!(entered.recv().await, Some(root));
            if matches!(moment, Moment::FinalRead) {
                // Independent client. Withhold the last response until revoke
                // completes. This documents why this path must stay gated.
                let (read, wait) = tokio::sync::oneshot::channel();
                *lock(&api.permit_read) = Some(read);
                api.resume.notify_one();
                wait.await.unwrap();
                *lock(&api.delegation) = None;
            }
            if matches!(moment, Moment::Processing) {
                if matches!(case, Delivery::Personal | Delivery::Delegated) {
                    *lock(&api.delegation) = None;
                } else if matches!(case, Delivery::SeatGrant) {
                    lock(&api.seat_grants).grants.clear();
                } else {
                    lock(&api.me)
                        .office
                        .as_mut()
                        .unwrap()
                        .execution_proxies
                        .clear();
                }
            }
            api.resume.notify_one();
        }
        // With one permit, the marker cannot enter until the tested turn returns.
        let marker_seq = marker.seq;
        send(marker);
        assert_eq!(entered.recv().await, Some(marker_seq));
        let prompts = lock(&agent.prompts).clone();
        shutdown.cancel();
        api.resume.notify_one();
        handle.await.unwrap().unwrap();
        assert_eq!(
            prompts,
            if matches!(moment, Moment::Queued | Moment::Processing) {
                vec![]
            } else {
                vec![expected]
            },
            "root {root:?}"
        );
        if matches!(moment, Moment::Processing) {
            assert!(lock(&api.events).iter().any(|event| {
                event.thread == Some(root)
                    && StatusPayload::of(event).is_some_and(|s| s.state == StatusState::Active)
            }));
        }
    }

    #[tokio::test]
    async fn delivery_rechecks_seat_grant_and_secretary_proxy_before_turn() {
        check_revoked_delivery(false).await;
    }

    #[tokio::test]
    async fn unavailable_office_cannot_reuse_cached_proxy() {
        check_revoked_delivery(true).await;
    }

    async fn check_revoked_delivery(fail_me: bool) {
        let committee: CommitteeId = "refund-v2".parse().unwrap();
        let seat_name: SenatorName = "a2a-runner".parse().unwrap();
        let (api, tx) = MockSenate::new(false);
        grant_proxy(&api);

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let agent = Arc::new(RecordingAgent {
            prompts: Mutex::new(Vec::new()),
            gate: Some((entered.clone(), release.clone())),
        });
        let mut config = SeatConfig::new(seat_name.clone(), vec![committee.clone()]);
        config.max_concurrent_turns = 1;
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(
            A2aSenator::with_text_agent(api.clone(), agent.clone(), config).run(shutdown.clone()),
        );

        // Hold turn slot 1 busy.
        let blocker = NewEvent::new(
            committee.clone(),
            Kind::Question,
            Address::senator(&"bob".parse().unwrap()),
            "busy-turn",
        )
        .to(Address::senator(&seat_name))
        .into_event(Seq(1), chrono::Utc::now());
        tx.send(StreamItem::Event(Box::new(blocker))).unwrap();
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();

        api.checked_me.notified().await; // Consume the initial /me lookup.
        // Enqueue a collaborator SeatGrant request (granted at arrival, revoked before turn)
        // and a SecretaryProxy forwarded request (proxy revoked before turn).
        let [collab, triage, proxy, root, note, marker] = delivery_events(&committee, &seat_name);
        for event in [collab, triage, proxy] {
            tx.send(StreamItem::Event(Box::new(event))).unwrap();
        }

        lock(&api.me)
            .office
            .as_mut()
            .unwrap()
            .execution_proxies
            .clear();
        *lock(&api.fail_me) = fail_me;
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), api.checked_me.notified())
            .await
            .unwrap();

        // Recover a pre-restart thread. A follow-up execution grant is
        // another point of action, even though it arrives as a note.
        lock(&api.events).push(root);
        tx.send(StreamItem::Event(Box::new(note))).unwrap();
        tokio::time::timeout(Duration::from_secs(2), api.checked_me.notified())
            .await
            .unwrap();

        tx.send(StreamItem::Event(Box::new(marker))).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if lock(&agent.prompts)
                .iter()
                .any(|p| p == "after-revocations")
            {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for marker");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            *lock(&agent.prompts),
            vec!["busy-turn".to_owned(), "after-revocations".to_owned()]
        );

        shutdown.cancel();
        handle.await.unwrap().unwrap();
    }
}
