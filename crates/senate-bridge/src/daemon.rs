//! The per-machine daemon.
//!
//! # One person, several agents
//!
//! The daemon holds one person's token and seats one junior senator per kind
//! of coding agent it serves: every registered session speaks as one agent
//! ([`crate::agent`]: `<person>/claude` for Claude Code, `<person>/codex`
//! for Codex, unless renamed or pinned). Everything the server keeps per
//! senator is kept per agent here too: each agent has its own stream on
//! each committee, its own `delivered` and `read` cursors, heartbeat,
//! checkpoints, queue and inbox. Two agents of one person on one committee
//! never see each other's directed messages and never share a cursor.
//!
//! Tasks, all sharing one `Shared` state:
//!
//! - **IPC server** on `bridge.sock` ([`crate::ipc`]): hooks, MCP, status.
//! - **Supervisor**: keeps one stream worker per (agent, committee) — each
//!   live bound session's agent on its committee, plus the committees in
//!   `senate.toml` for every agent this machine has a session of on record.
//!   A configured committee opens nothing for an agent that has never had a
//!   session here, so configuration alone never seats an agent.
//! - **Stream workers** (`stream` module): seed the agent's cursor on first
//!   join, then hold the SSE stream (`?senator=<agent>`) with reconnect and
//!   `Last-Event-ID` = the agent's durable `delivered` cursor, plus cursor
//!   reports and the agent's heartbeat every [`Timing::heartbeat`].
//! - **Batcher**: once directed events stop arriving for
//!   [`Timing::batch_window`], routes every pending item to one session of
//!   its agent and pushes each session's items as one message through the
//!   [`Ladder`].
//! - **Sweeper**: marks sessions whose Claude process is gone as stale and
//!   prunes old state.
//!
//! # Which Senate
//!
//! `GET /v1/me` names the person and the Senate the server serves, by its
//! name and the Senate above ([`senate_core::api::Me::senate`],
//! [`senate_core::api::Me::parent`]), with its people: every other senator
//! is an agent. The daemon checks the person against `senate.toml` and
//! shows the Senate's path wherever it says what it is connected to
//! (`status`, the session-start orientation).
//!
//! # First join
//!
//! An agent with no local cursor on a committee (never joined on this
//! machine, or reset) starts at that agent's `delivered` cursor on the
//! server when that is set and still inside the log, else at the
//! committee's head. A fresh bridge does not replay history; `catch_up`
//! reads it. A machine that already has a cursor resumes from it.
//!
//! # Log epochs
//!
//! Seqs mean something only within one epoch of the server's log. The
//! daemon records the epoch it last saw in `state.db` and compares it with
//! `/v1/me` at start and with the epoch header of every stream it opens and
//! every page it reads. A different epoch, or a 409 `cursor_ahead` (the same
//! fact seen from the server's side), means the log was reset: the cursors
//! and queue rows of the old log are dropped with a warning and the affected
//! committees re-join from their new heads.
//!
//! # Pushes
//!
//! Pushes to one session's inbox are at least [`Timing::push_spacing`]
//! apart, including the parts of a backlog too big for one message. A batch
//! the inbox does not take is held for the session's hooks and retried
//! through the inbox with backoff ([`Timing::retry_base`] doubling to
//! [`Timing::retry_max`], [`INBOX_RETRIES`] times); while it is held, nothing
//! newer is pushed to that session ahead of it. A Codex session is pushed
//! the same way through its app-server instead of an inbox
//! ([`crate::delivery::codex`], `[codex]` in `senate.toml`), with the same
//! spacing, hold and retries. Its hooks never carry items: what waits for a
//! Codex session when it registers, or is held after a failed push, is
//! pushed through the app-server once its hook has run.
//!
//! # Task threads
//!
//! A root that [`needs_triage`] waits for the Speaker's verdict, at most
//! [`Timing::triage_wait`], and is then pushed with the verdict in its header
//! (`unsure` when none came). It waits only on a Senate whose server says a
//! Speaker judges roots there ([`Me::triaged`](senate_core::api::Me::triaged));
//! elsewhere no verdict will ever come, and it is pushed at once. While one waits, the rest of its session's
//! push waits with it, so a backlog stays one message in seq order. A
//! `needs_human` verdict cancels it; a status
//! with a `takeover` cancels everything of that thread not yet pushed, and
//! so does the Speaker's answer for one of this bridge's agents given while
//! it had taken over for it (`meta.takeover`, not provisional): the agent's
//! hand-back note lists it, so the question is not pushed again on return.
//! The session a root is first pushed to owns its thread, together with
//! its agent ([`TaskOwner`]): later events in the thread for that agent go
//! to that session while it is live.
//!
//! # Checkpoints
//!
//! Besides the `checkpoint` tool ([`crate::checkpoint`]), the daemon writes
//! one on its own when a bound worktree changes commit or branch (polled
//! every [`Timing::checkpoint_poll`]), every [`Timing::checkpoint_interval`]
//! while a session stays open, and when a session ends. An automatic
//! checkpoint is skipped if the agent's latest one has the same branch,
//! commit, pushed state and files. Worktrees are tracked by (agent, root), so two
//! sessions of one agent in one worktree write one checkpoint, and two
//! agents in one worktree each write their own (from the same
//! `.senate/` files, which belong to the worktree).
//!
//! # The companion session
//!
//! With `[companion] enabled = true`, a directed question that no live
//! session of its agent can take — none bound to its committee, or none
//! seen for `idle_secs` — is given to a headless fork of that agent's
//! latest Claude Code session on the committee ([`crate::companion`]); the
//! item is in flight for
//! the companion meanwhile, delivered (`via = companion`) if it answers and
//! back to pending if not. Outside the per-session ladder, since there is
//! no session to deliver to; its outcome is
//! [`DeliveryOutcome::Spawned`].
//!
//! # Bounds
//!
//! With no session of an agent bound to a committee, at most
//! [`PENDING_CAP`] of that agent's items wait; older ones are dropped and
//! the next push says how many. Ended and stale sessions, and delivered
//! items, are forgotten after 7 days.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::local;
use anyhow::{Context, bail, ensure};
use senate_core::alias::{AliasMatch, AliasName};
use senate_core::api::{self, Heartbeat};
use senate_core::continuity::{DECISIONS_FILE, OPEN_FILE, PROGRESS_FILE};
use senate_core::{
    Address, BranchNaming, Brief, CheckpointFiles, CheckpointPayload, CheckpointTrigger,
    CommitteeId, DutyPayload, Event, EventId, Kind, Locale, Locator, Name, NewEvent,
    PROPOSAL_DECISION, People, Refs, SenatePath, SenatorName, Seq, SpeakerSeat, StatusPayload,
    StatusState, TaskOwner, TriagePayload, TriageVerdict, is_provisional, meta, needs_triage,
};
use serde::Serialize;
use tokio::sync::{Notify, RwLock, RwLockReadGuard, broadcast, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::agent::{self, AgentSource, Seating};
use crate::approvals::Relay;
use crate::catch_up::{self, CatchUpItem};
use crate::checkpoint;
use crate::client::{self, ApiClient, ApiClientError, Decoded, RawPage};
use crate::companion::{self, CompanionConfig};

use crate::config::BridgeConfig;
use crate::delivery::codex::{CodexAppServerAdapter, CodexConfig};
use crate::delivery::{Batch, DeliveryOutcome, Ladder};
use crate::format;
use crate::ipc::{
    self, ApprovalsReply, ApproveReply, BoundReply, CatchUpReply, CheckpointReply, CommitteeStatus,
    EscalateReply, HookDropReport, HookDropStatus, HookEvent, HookReply, HookReport, InboxReply,
    IpcError, JoinReply, Pong, Posted, RecipientNote, Reply, Request, SayKind, SearchReply,
    SessionSelector, StatusReply, ThreadReply, ThreadSeen, WatchEvent, codes,
};
use crate::kernel_process;
use crate::notify::{News, Notifications, NotifyConfig};
use crate::paths::Paths;
use crate::routing;
use crate::session::{self, Runtime, Session, SessionState};
use crate::state::{ItemKey, ItemStatus, QueueItem, SessionUpsert, Store, StoreError};
use crate::stream::{self, CommitteeWorker};

mod acp_approvals;
mod activity;
pub(crate) mod approval_guard;
mod cleanup;
pub mod default_secretary;
mod delivery_check;
mod desk_decision;
mod desk_open;
mod execution_auth;
mod front;
mod host_policy;
mod hosted_approvals;
mod hosts;
mod model_catalog;
mod observe;
mod observe_tools;
mod pause;
#[path = "daemon/stats.rs"]
mod personal_stats;
mod preside;
mod remote_app;
mod remote_approve;
mod replace;
mod roles;
mod roster;
mod secretary_work;
mod session_attention;
mod session_drop;
mod session_history;
mod session_timeline;
use crate::host::evidence::{self, Hook};
mod spawn_attempt;
mod terminal_use;

pub(crate) use front::Front;

/// Largest single inbox message, in chars.
pub const INBOX_MAX_CHARS: usize = 20_000;
/// Most events in one inbox message.
pub const MAX_BATCH_EVENTS: usize = 50;
/// Claude Code's cap on one hook's `additionalContext`, in chars.
pub const HOOK_CONTEXT_MAX: usize = 10_000;
/// Most items kept for a committee no session is bound to.
pub const PENDING_CAP: usize = 200;
/// Inbox retries of a held batch before it waits for the session's hooks
/// alone (until a hook or a successful push resets the count).
pub const INBOX_RETRIES: u32 = 6;
/// Delivered and cancelled queue records expire after this.
const RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);
/// Bound on the gallop-and-bisect search for a committee's head.
const HEAD_PROBES: usize = 128;
/// Bound on fetching committee context while a SessionStart hook waits.
const HOOK_COMMITTEE_TIMEOUT: Duration = Duration::from_secs(1);
/// Hook context kept for the backlog when the brief would crowd it out.
const HOOK_BACKLOG_RESERVE: usize = 2_000;
/// Bound on one push into a Codex thread: connect, read, start or steer.
const CODEX_PUSH_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a receipt waits to learn whether its recipients have a session
/// open ([`Shared::recipient_notes`]); past it, it says nothing of them.
const RECIPIENT_NOTE_TIMEOUT: Duration = Duration::from_secs(2);
/// Events a `watch` connection may fall behind by before it is told it
/// lagged.
const WATCH_CAPACITY: usize = 256;
/// Events remembered as announced to the person.
const ANNOUNCED_CAP: usize = 1024;

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// Heartbeat (and cursor report) period per committee.
    pub heartbeat: Duration,
    /// Quiet time that closes a batch.
    pub batch_window: Duration,
    /// Longest a batch waits for quiet.
    pub batch_max_wait: Duration,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    /// No SSE data (including pings) for this long means the stream is dead.
    pub stall_timeout: Duration,
    /// Delay before reporting a moved cursor.
    pub cursor_debounce: Duration,
    /// Session liveness sweep period.
    pub sweep: Duration,
    /// Bound on connecting to / writing an inbox socket.
    pub inbox_timeout: Duration,
    /// Least time between two pushes into one session's inbox.
    pub push_spacing: Duration,
    /// First wait before retrying a batch the inbox did not take; doubles
    /// per failure up to `retry_max`.
    pub retry_base: Duration,
    pub retry_max: Duration,
    /// Longest a root that needs triage waits for the Speaker's verdict
    /// before it is pushed as `unsure` ([`senate_core::task`]).
    pub triage_wait: Duration,
    /// How often each live bound session's `HEAD` is compared with the last
    /// one seen (a new commit is a checkpoint).
    pub checkpoint_poll: Duration,
    /// Time between automatic checkpoints of an open session.
    pub checkpoint_interval: Duration,
    /// The bounds of the delivery check.
    pub check: CheckTiming,
    /// How long a hosted TUI showing a choice must have written nothing
    /// before its host reports a prompt waiting ([`crate::host::prompt`]).
    pub screen_prompt_quiet: Duration,
    /// How long a session asked to pause must be quiet after its
    /// checkpoint before its terminal is stopped.
    pub pause_quiet: Duration,
    /// The most `pause_on_shutdown` spends pausing, all sessions together
    /// ([`crate::config::SHUTDOWN_PAUSE_SECS`]).
    pub shutdown_pause: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            heartbeat: Duration::from_secs(60),
            batch_window: Duration::from_secs(1),
            batch_max_wait: Duration::from_secs(5),
            backoff_base: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            stall_timeout: Duration::from_secs(3 * api::SSE_PING_SECS),
            cursor_debounce: Duration::from_secs(2),
            sweep: Duration::from_secs(30),
            inbox_timeout: Duration::from_secs(3),
            push_spacing: Duration::from_secs(2),
            retry_base: Duration::from_secs(5),
            retry_max: Duration::from_secs(60),
            triage_wait: Duration::from_secs(senate_core::task::TRIAGE_WAIT_SECS),
            checkpoint_poll: Duration::from_secs(60),
            checkpoint_interval: Duration::from_secs(2 * 3600),
            check: CheckTiming::default(),
            screen_prompt_quiet: crate::host::prompt::QUIET,
            pause_quiet: Duration::from_secs(10),
            shutdown_pause: Duration::from_secs(crate::config::SHUTDOWN_PAUSE_SECS),
        }
    }
}

/// The bounds of the delivery check: when a session with something unseen
/// is woken, and when its sender and chair are told it is not getting
/// through (the `delivery_check` module has the mechanism).
#[derive(Debug, Clone, Copy)]
pub struct CheckTiming {
    /// How long a hosted TUI must have been quiet (nothing written, nobody
    /// typing) before its host types the wake line into it.
    pub wake_quiet: Duration,
    /// How long a message a runtime took may be missing from an idle
    /// session's own record before the session is woken.
    pub seen_within: Duration,
    /// Least time between two wakes of one session.
    pub wake_spacing: Duration,
    /// How long a message may wait behind a prompt, a person's draft, or in
    /// a terminal Senate does not host before the sender and the chair are
    /// told.
    pub stuck_after: Duration,
    /// How long a session may work without a pause, a message unseen,
    /// before they are told that much.
    pub busy_after: Duration,
}

impl Default for CheckTiming {
    fn default() -> Self {
        Self {
            wake_quiet: Duration::from_secs(10),
            seen_within: Duration::from_secs(45),
            wake_spacing: Duration::from_secs(60),
            stuck_after: Duration::from_secs(5 * 60),
            busy_after: Duration::from_secs(30 * 60),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DaemonOptions {
    pub paths: Paths,
    pub config: BridgeConfig,
    pub timing: Timing,
    /// How to post desktop notifications for what is addressed to the
    /// person ([`crate::notify`]); `None` posts none. `[notify] desktop =
    /// false` in `senate.toml` turns it off too.
    pub desktop: Option<crate::notify::Desktop>,
}

/// A connected client that shows notifications itself: while one is, the
/// daemon posts no desktop notification.
pub(crate) struct AppClient(Arc<std::sync::atomic::AtomicUsize>);

impl AppClient {
    pub(crate) fn enter(count: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count.clone())
    }
}

impl Drop for AppClient {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One event off an agent's stream on a committee.
pub(crate) enum Incoming {
    Event(Box<Event>),
    /// An event this build cannot decode, known only by its seq.
    Undecodable {
        seq: Seq,
        error: String,
    },
}

impl Incoming {
    fn seq(&self) -> Seq {
        match self {
            Self::Event(e) => e.seq,
            Self::Undecodable { seq, .. } => *seq,
        }
    }
}

/// Why a stream must drop its cursor(s) and reconnect.
pub(crate) enum Resync {
    /// The server's log has a new epoch: every committee is affected.
    Epoch(String),
    /// The server says this committee's cursor is beyond its log.
    CursorAhead,
    /// Another worker resynced since this connection began.
    Moved,
}

impl fmt::Display for Resync {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Epoch(e) => write!(f, "the server's log has a new epoch ({e})"),
            Self::CursorAhead => f.write_str("the server says the cursor is beyond its log"),
            Self::Moved => f.write_str("the log was resynced"),
        }
    }
}

/// Why intake stopped.
pub(crate) enum Intake {
    Resync(Resync),
    Failed(anyhow::Error),
}

impl From<StoreError> for Intake {
    fn from(e: StoreError) -> Self {
        Self::Failed(e.into())
    }
}

enum EpochCheck {
    Same,
    Changed(String),
}

/// Inbox pacing and retries for one session.
#[derive(Debug, Default)]
struct PushState {
    last_attempt: Option<Instant>,
    /// Consecutive batches the inbox did not take.
    failures: u32,
    retry_at: Option<Instant>,
}

/// Where a pending item goes now.
enum Route<'a> {
    To(&'a Session),
    /// Held for a triage verdict until `until`; it will go to `to`. The
    /// batcher holds the rest of that session's push too, so a backlog stays
    /// one message in seq order.
    Wait {
        until: Instant,
        to: Option<&'a Session>,
    },
    Nowhere,
}

enum Hold {
    Ready,
    Until(Instant),
    /// Retries are used up; items wait for the session's hooks.
    Indefinitely,
}

/// One agent's stream on one committee: the unit everything the bridge
/// keeps per stream is keyed by.
type Seat = (SenatorName, CommitteeId);
/// The branch a session is on now and what it is bound to there.
type Rebind = (Option<String>, Option<CommitteeId>);

const AGY_HOST_PROOF_TTL: Duration = Duration::from_secs(60);
struct AgyHostObservation {
    process: kernel_process::ProcessIdentity,
    session_id: String,
    at: Instant,
}

#[derive(Default)]
struct HookDrops {
    count: u64,
    last: Option<(chrono::DateTime<chrono::Utc>, HookDropReport)>,
    hosts: VecDeque<HostHookDrop>,
    last_log: Option<Instant>,
}

struct HostHookDrop {
    id: EventId,
    received: Instant,
    at: chrono::DateTime<chrono::Utc>,
}

impl HookDrops {
    const HOST_WARNING_AGE: Duration = Duration::from_secs(5 * 60);
    const LOG_INTERVAL: Duration = Duration::from_secs(60);

    /// Returns whether to write a daemon log line. Status counts every report.
    fn record(
        &mut self,
        report: &HookDropReport,
        received: Instant,
        at: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        self.count = self.count.saturating_add(1);
        self.last = Some((at, report.clone()));
        if let Some(id) = &report.host_id {
            self.hosts.retain(|drop| drop.id != *id);
            if self.hosts.len() >= 64 {
                self.hosts.pop_front();
            }
            self.hosts.push_back(HostHookDrop {
                id: id.clone(),
                received,
                at,
            });
        }
        if self
            .last_log
            .is_some_and(|last| received.duration_since(last) < Self::LOG_INTERVAL)
        {
            return false;
        }
        self.last_log = Some(received);
        true
    }

    fn clear(&mut self, id: &EventId, began: Instant) {
        // A hook already in progress cannot clear a report received after it started.
        self.hosts
            .retain(|drop| &drop.id != id || drop.received >= began);
    }

    fn active_hosts(&self, now: Instant) -> BTreeMap<EventId, chrono::DateTime<chrono::Utc>> {
        self.hosts
            .iter()
            .filter(|drop| now.duration_since(drop.received) < Self::HOST_WARNING_AGE)
            .map(|drop| (drop.id.clone(), drop.at))
            .collect()
    }
}

pub(crate) struct Shared {
    managed_health: senate_core::managed::Health,
    server_managed: Mutex<Vec<senate_core::managed::Status>>,
    scope_fixture: bool,
    #[cfg(target_os = "macos")]
    protected_hosting: bool,
    pub(crate) config: BridgeConfig,
    /// Everything written for people and agents is in this language.
    pub(crate) locale: Locale,
    /// Set when `committee_from_branch` is on: the naming a branch name is
    /// read by to find a committee.
    convention: Option<BranchNaming>,
    /// Who this bridge's agents are: the person runs them.
    seating: Mutex<Seating>,
    /// The Senate served, as `/v1/me` last said: its path and its people.
    senate: Mutex<Option<(SenatePath, People)>>,
    /// Whether a Speaker judges roots on this Senate, as `/v1/me` last said;
    /// until it has said, as if it does.
    triaged: AtomicBool,
    /// Local explicit opt-in receiver bypass for cross-committee execution auth.
    unsafe_ignore_execution_auth: AtomicBool,
    /// Who holds this Senate's Speaker's seat, as `/v1/me` last said.
    speaker: Mutex<Option<SpeakerSeat>>,
    pub(crate) store: Arc<Store>,
    pub(crate) api: ApiClient,
    observe: Option<Arc<senate_observe::Registry>>,
    /// The Senate above, when the machine's Senate is a child of it
    /// ([`BridgeConfig::uplink`]): asked second when a qualified name is
    /// resolved, written to with the person's token there.
    pub(crate) uplink: Option<ApiClient>,
    pub(crate) ladder: Ladder,
    pub(crate) timing: Timing,
    streams: Mutex<BTreeMap<Seat, CommitteeWorker>>,
    activity: activity::ActivityHub,
    /// Wakes the batcher.
    pub(crate) work: Notify,
    /// Wakes the supervisor.
    committees_changed: Notify,
    /// The resync generation. Intake holds it shared while it writes, so a
    /// resync (which holds it exclusively and bumps it) never interleaves
    /// with an event from the old log.
    generation: RwLock<u64>,
    /// Announces each new generation to the stream workers.
    resyncs: watch::Sender<u64>,
    /// A manual rebind waits for pushes and hooks using the previous seat to finish.
    session_bindings: RwLock<()>,
    hosts: hosts::Launches,
    worktree_lifecycle: RwLock<()>,
    spawn_aliases: tokio::sync::Mutex<()>,
    /// One default-secretary ensure at a time, so two never start two.
    secretary_ensure: tokio::sync::Mutex<()>,
    /// Serializes the attempt lookup, launch, and durable receipt.
    spawn_attempts: tokio::sync::Mutex<()>,
    escalations: Mutex<BTreeMap<CommitteeId, session_attention::Escalations>>,
    display_aliases: Mutex<Option<(Instant, senate_core::alias::KnownAliases)>>,
    host_notices_ready: Notify,
    active_stop_notices: Mutex<BTreeMap<EventId, SenatorName>>,
    hosted_approvals: hosted_approvals::Monitor,
    terminal_use: terminal_use::Monitor,
    hook_drops: Mutex<HookDrops>,
    codex_transport: crate::delivery::codex::Transport,
    codex_routes: crate::delivery::codex::Routes,
    owned_codex_backends: bool,
    host_binary: PathBuf,
    pushes: Mutex<HashMap<String, PushState>>,
    /// Automatic checkpoints, per agent and worktree root.
    auto: Mutex<HashMap<(SenatorName, PathBuf), AutoCheckpoint>>,
    /// The daemon's home, handed to companion sessions.
    home: PathBuf,
    /// Sessions whose committee changed because their worktree's branch
    /// did, not yet told: the branch they are on, and what they are bound
    /// to now.
    rebinds: Mutex<HashMap<String, Rebind>>,
    agy_host_observed: Mutex<HashMap<EventId, AgyHostObservation>>,
    /// What the delivery check remembers of each session with something
    /// not known seen.
    checks: delivery_check::Checks,
    /// Prompt hooks without a matching Stop or SessionEnd in this daemon run.
    working_sessions: Mutex<HashMap<String, Instant>>,
    desk_decisions: tokio::sync::Mutex<()>,
    session_titles: Arc<tokio::sync::Mutex<crate::timeline::TitleCache>>,
    history_titles: Mutex<crate::timeline::TitleCache>,
    history_index: Mutex<()>,
    history_background: session_history::Background,
    stats: personal_stats::Background,
    /// Each agent's latest checkpoint it wrote itself (the tool, not an
    /// automatic one) this run: when, and its seq. `session pause` waits
    /// for one newer than its request.
    tool_checkpoints: Mutex<HashMap<SenatorName, (Instant, Seq)>>,
    companion_config: CompanionConfig,
    /// The companion running now, if any (one at a time).
    companion: Mutex<Option<companion::Running>>,
    /// Questions a companion already had this run.
    companion_tried: Mutex<BTreeSet<ItemKey>>,
    /// Codex approval requests ([`crate::approvals`]).
    relay: Arc<Relay>,
    /// Everything `watch` connections are told.
    watch: broadcast::Sender<WatchEvent>,
    /// Desktop notifications for what is addressed to the person.
    notifications: Option<Notifications>,
    /// Events already announced to the person (every agent's stream carries
    /// each one): the newest [`ANNOUNCED_CAP`].
    announced_to_person: Mutex<BTreeSet<(CommitteeId, Seq)>>,
    /// Commission notification signals deduplicated across cross-committee origin + destination.
    announced_commissions:
        Mutex<BTreeSet<(CommitteeId, Seq, senate_core::CommissionSignalKind, String)>>,
    /// Cached root metadata per thread for evaluating `is_sponsored_by`.
    thread_roots: Mutex<BTreeMap<(CommitteeId, Seq), senate_core::CommissionRoot>>,
    /// Agents whose work on a committee is reassigned to one of mine
    /// ([`routing::Covering`]).
    covering: Mutex<routing::Covering>,
    /// Each seat's duty as its committee last said: seeded from the
    /// presence page when a stream opens, then from duty notes as they
    /// arrive. For `status`.
    duties: Mutex<BTreeMap<(CommitteeId, SenatorName), String>>,
    /// This Senate's place among those the machine serves.
    index: usize,
    /// Live Codex sessions of every Senate, for the shared approvals relay.
    codex_sessions: Arc<Mutex<BTreeMap<usize, Vec<String>>>>,
    /// Docket items each presiding session has been told of.
    announced: Mutex<HashMap<String, BTreeSet<(CommitteeId, Seq)>>>,
    /// The Speaker's office, as `/v1/me` last said.
    office: Mutex<Option<senate_core::Office>>,
    /// The child Senates, as `/v1/me` last said.
    children: Mutex<Vec<senate_core::api::ChildSenate>>,
    /// Each committee's chair ([`roles`]).
    chairs: Mutex<BTreeMap<CommitteeId, roles::ChairCache>>,
    /// Agents the companion is registered as a secretary of, this run.
    companion_registered: Mutex<BTreeSet<SenatorName>>,
    /// Committees whose docket may have changed what a local agent covers
    /// as its principal's secretary ([`roles`]).
    cover_dirty: Mutex<BTreeSet<CommitteeId>>,
    /// Items queued for a local secretary to cover that were not yet pushed
    /// or withdrawn.
    cover_open: Mutex<BTreeSet<ItemKey>>,
    /// Committees whose chair moved from one senator to another: what
    /// waits on `chair` there is to be handed to the new chair ([`roles`]).
    chair_moved: Mutex<BTreeSet<CommitteeId>>,
}

/// What the automatic checkpoints know of one worktree.
#[derive(Debug)]
struct AutoCheckpoint {
    /// The commit and branch of `HEAD` when last polled.
    head: String,
    branch: Option<String>,
    /// The last automatic checkpoint considered (or when the worktree was
    /// first seen).
    last: Instant,
}

/// A running daemon. Dropping it does not stop it; call [`DaemonHandle::shutdown`].
pub struct DaemonHandle {
    front: Arc<Front>,
    shutdown: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
    socket: PathBuf,
}

impl DaemonHandle {
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The state database of the Senate served (tests and diagnostics).
    pub fn store(&self) -> &Store {
        &self.front.senates()[0].store
    }

    /// Drive the queue from an in-process test fixture. The production
    /// transport can only reach this queue from the signed app.
    #[doc(hidden)]
    #[cfg(all(target_os = "macos", debug_assertions))]
    pub async fn confirm_next_app_fixture(&self) -> bool {
        let queue = &self.front.app_confirmations;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(confirmed) = queue.confirm_fixture() {
                    return confirmed;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or(false)
    }

    /// Run the daemon's real process-tree caller check for `peer` and
    /// `request` without the disposable-fixture shortcut (tests only).
    #[doc(hidden)]
    #[cfg(debug_assertions)]
    pub async fn check_caller_for_test(
        &self,
        peer: Option<u32>,
        request: &Request,
    ) -> Result<(), IpcError> {
        let guidance =
            approval_guard::agent_refusal_guidance(request, self.front.primary().config.locale);
        self.front.refuse_agent_caller(peer, guidance).await
    }

    /// SIGTERM's first step, for each Senate with `pause_on_shutdown`:
    /// pause every running hosted session, within
    /// [`Timing::shutdown_pause`]. A session not paused by then is recorded
    /// paused all the same. Nothing for a Senate without the option.
    pub async fn pause_for_shutdown(&self) {
        self.shutdown_pauser().pause().await;
    }

    /// What pauses this daemon's sessions at SIGTERM, for a supervisor that
    /// receives the signal while the handle is with a component.
    pub fn shutdown_pauser(&self) -> ShutdownPauser {
        ShutdownPauser {
            front: self.front.clone(),
        }
    }

    /// Stop every task, report final cursors, remove the socket.
    pub async fn shutdown(self) {
        // An error means every receiver is already gone, which is the goal.
        let _ = self.shutdown.send(true);
        self.front.relay().stop_all();
        for task in self.tasks {
            if let Err(e) = task.await {
                tracing::warn!("daemon task ended abnormally: {e}");
            }
        }
        if let Err(e) = std::fs::remove_file(&self.socket) {
            tracing::debug!("removing {}: {e}", self.socket.display());
        }
    }
}

/// [`DaemonHandle::pause_for_shutdown`], apart from the handle.
#[derive(Clone)]
pub struct ShutdownPauser {
    front: Arc<Front>,
}

impl ShutdownPauser {
    /// See [`DaemonHandle::pause_for_shutdown`].
    pub async fn pause(&self) {
        let pauses = self
            .front
            .senates()
            .iter()
            .filter(|shared| shared.config.pause_on_shutdown)
            .map(|shared| shared.pause_all_within(shared.timing.shutdown_pause));
        futures::future::join_all(pauses).await;
    }
}

/// The signed app's side of the confirmation queue, for in-process test
/// fixtures (debug builds on macOS only). The production transport reaches
/// the queue only from the code-authenticated app.
#[doc(hidden)]
#[cfg(all(target_os = "macos", debug_assertions))]
#[derive(Clone)]
pub struct AppConfirmationFixture {
    front: Arc<Front>,
}

#[cfg(all(target_os = "macos", debug_assertions))]
impl AppConfirmationFixture {
    /// Answer the next prompt (waiting up to five seconds for one), as the
    /// person would in the app: its reason, or `None` when none came.
    pub async fn answer_next(&self, approved: bool) -> Option<String> {
        let queue = &self.front.app_confirmations;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some((true, reason)) = queue.answer_fixture(approved) {
                    return reason;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .ok()
    }

    /// The prompts waiting now; it also marks the app present, as its poll
    /// does, so the next prompt is queued for it.
    pub fn pending(&self) -> usize {
        self.front.app_confirmations.pending_fixture()
    }

    /// How long an agent-initiated confirmation waits for the person.
    pub fn set_lifetime(&self, lifetime: Duration) {
        *self
            .front
            .confirmation_lifetime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = lifetime;
    }
}

#[cfg(all(target_os = "macos", debug_assertions))]
impl ShutdownPauser {
    /// The confirmation queue of the daemon this pauses (tests only).
    #[doc(hidden)]
    pub fn app_confirmations(&self) -> AppConfirmationFixture {
        AppConfirmationFixture {
            front: self.front.clone(),
        }
    }
}

/// Run until SIGINT or SIGTERM.
pub async fn run(options: DaemonOptions) -> anyhow::Result<()> {
    let handle = start(options).await?;
    #[cfg(unix)]
    let terminated = {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            r = tokio::signal::ctrl_c() => { r?; false }
            _ = term.recv() => true,
        }
    };
    // A Windows console process gets ctrl-c (and ctrl-break, close).
    #[cfg(windows)]
    let terminated = {
        tokio::signal::ctrl_c().await?;
        false
    };
    tracing::info!("shutting down");
    if terminated {
        handle.pause_for_shutdown().await;
    }
    handle.shutdown().await;
    Ok(())
}

pub async fn start(options: DaemonOptions) -> anyhow::Result<DaemonHandle> {
    let host_binary =
        std::env::current_exe()?.with_file_name(format!("senate{}", std::env::consts::EXE_SUFFIX));
    start_bridge(options, host_binary, false, None, None, false, None).await
}

/// Start the bridge against the owning process's private Senate router.
pub async fn start_in_process(
    options: DaemonOptions,
    observe: Option<Arc<senate_observe::Registry>>,
    observe_consent: Option<Arc<senate_observe::AppConsentedGrants>>,
    local: crate::client::LocalTransport,
) -> anyhow::Result<DaemonHandle> {
    let host_binary =
        std::env::current_exe()?.with_file_name(format!("senate{}", std::env::consts::EXE_SUFFIX));
    start_bridge(
        options,
        host_binary,
        true,
        observe,
        observe_consent,
        false,
        Some(local),
    )
    .await
}

/// Start an unsigned, disposable machine fixture. The scope fixture still
/// checks the build and home before allowing fixture callers.
#[doc(hidden)]
pub async fn start_in_process_fixture(
    options: DaemonOptions,
    observe: Option<Arc<senate_observe::Registry>>,
    observe_consent: Option<Arc<senate_observe::AppConsentedGrants>>,
    local: crate::client::LocalTransport,
) -> anyhow::Result<DaemonHandle> {
    let host_binary =
        std::env::current_exe()?.with_file_name(format!("senate{}", std::env::consts::EXE_SUFFIX));
    start_bridge(
        options,
        host_binary,
        true,
        observe,
        observe_consent,
        true,
        Some(local),
    )
    .await
}

/// Start the bridge with a companion Senate CLI at an explicit path.
pub async fn start_with_host_binary(
    options: DaemonOptions,
    host_binary: PathBuf,
) -> anyhow::Result<DaemonHandle> {
    start_bridge(options, host_binary, false, None, None, true, None).await
}

fn debug_scope_fixture(home: &Path, fixture_bootstrap: bool) -> bool {
    #[cfg(target_os = "macos")]
    let unsigned = crate::app_confirmation::team().is_none();
    #[cfg(not(target_os = "macos"))]
    let unsigned = true;
    cfg!(debug_assertions)
        && unsigned
        // A test of the caller checks themselves turns the fixture off.
        && std::env::var_os(crate::testenv::STRICT_IDENTITY_ENV).is_none()
        && (fixture_bootstrap || std::env::var_os(crate::testenv::CONFINE_ENV).is_some())
        && home.canonicalize().ok().is_some_and(|home| {
            std::env::temp_dir()
                .canonicalize()
                .ok()
                .is_some_and(|temp| home.starts_with(temp))
                || home.starts_with("/private/tmp")
        })
        && crate::testenv::confined(home)
}

async fn start_bridge(
    options: DaemonOptions,
    host_binary: PathBuf,
    in_process: bool,
    observe: Option<Arc<senate_observe::Registry>>,
    observe_consent: Option<Arc<senate_observe::AppConsentedGrants>>,
    fixture_bootstrap: bool,
    local: Option<crate::client::LocalTransport>,
) -> anyhow::Result<DaemonHandle> {
    #[cfg(not(target_os = "macos"))]
    let _ = observe_consent;
    let DaemonOptions {
        paths,
        mut config,
        timing,
        desktop,
    } = options;
    config
        .managed
        .validate_machine(&config.person)
        .map_err(anyhow::Error::msg)?;
    config.managed.resolve_paths(&paths.config());
    if local.is_none() {
        config.validate().map_err(anyhow::Error::msg)?;
    }
    if let Some(notice) = approval_guard::advisory_notice(config.locale) {
        tracing::warn!("{notice}");
    }
    if let Some(notice) =
        approval_guard::user_presence_auth_notice(config.locale, config.user_presence_auth())
    {
        tracing::warn!("{notice}");
    }
    paths.check_socket(config.locale)?;
    paths
        .ensure_home()
        .with_context(|| format!("creating {}", paths.home().display()))?;
    if let Some(notice) = crate::app_confirmation::security_status(&paths).1 {
        tracing::error!("{notice}");
    }

    let socket = paths.socket();
    if std::fs::symlink_metadata(&socket).is_ok() {
        if local::Stream::connect(&socket).await.is_ok() {
            bail!("a bridge daemon is already running on {}", socket.display());
        }
        std::fs::remove_file(&socket)
            .with_context(|| format!("removing stale {}", socket.display()))?;
    }

    let companion_config = CompanionConfig::load(&paths.config()).map_err(anyhow::Error::msg)?;
    if companion_config.enabled
        && let Some(note) =
            companion::note_once(paths.home(), &companion_config.name, config.locale)
    {
        tracing::warn!("{note}");
    }
    if companion_config.enabled {
        tracing::info!(
            bin = %companion_config.claude_bin.display(),
            "companion sessions are on: unanswerable questions go to a fork of the last session"
        );
    }
    let codex = CodexConfig::load(&paths.config()).map_err(anyhow::Error::msg)?;
    let codex = CodexAppServerAdapter {
        transport: codex.transport().map_err(anyhow::Error::msg)?,
        routes: Default::default(),
        lookup: None,
        timeout: CODEX_PUSH_TIMEOUT,
    };
    let (watch, _) = broadcast::channel(WATCH_CAPACITY);
    let app_clients = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut remote_notifier = None;
    let notifications = match desktop {
        Some(d)
            if NotifyConfig::load(&paths.config())
                .map_err(anyhow::Error::msg)?
                .desktop =>
        {
            remote_notifier = Some(d.notifier.clone());
            Some(Notifications::spawn(
                d.notifier,
                d.window,
                app_clients.clone(),
                config.locale,
            ))
        }
        _ => None,
    };
    let (signals, observed) = tokio::sync::mpsc::unbounded_channel();
    let relay = Arc::new(
        Relay::new(
            codex.transport.clone(),
            (timing.backoff_base, timing.backoff_max),
            watch.clone(),
        )
        .with_host_observer(signals)
        .with_routes(codex.routes.clone()),
    );
    tracing::debug!(transport = %codex.transport, "Codex sessions are pushed through the app-server");
    #[cfg(target_os = "macos")]
    let scope = crate::app_confirmation::team().and_then(|_| {
        crate::mac_scope::Scope::start(paths.home(), &config.security)
            .map_err(|error| {
                tracing::warn!(%error, "macOS person requests and protected hosting are unavailable");
            })
            .ok()
    });
    #[cfg(windows)]
    let win_scope = crate::win_scope::Scope::start(paths.home());
    let fixture = debug_scope_fixture(paths.home(), fixture_bootstrap);
    let common = Common {
        local,
        scope_fixture: fixture,
        #[cfg(target_os = "macos")]
        owned_codex_backends: scope.is_some(),
        #[cfg(target_os = "linux")]
        owned_codex_backends: crate::linux_scope::available(),
        #[cfg(windows)]
        owned_codex_backends: true,
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        owned_codex_backends: false,
        #[cfg(target_os = "macos")]
        protected_hosting: scope.is_some() || fixture,
        observe: observe.clone(),
        host_binary,
        timing,
        codex,
        relay: relay.clone(),
        watch: watch.clone(),
        notifications,
        companion_config,
        home: paths.home().to_path_buf(),
        codex_sessions: Arc::new(Mutex::new(BTreeMap::new())),
    };
    let shared = Shared::open(config, &paths.state_db(), 0, &common, in_process)?;
    verify_person(&shared).await?;
    let recovering = shared.store.begin_delivery_recovery()?;
    let remote = match crate::remote::Service::open(&paths).await {
        Ok(remote) => remote,
        Err(error) => {
            tracing::warn!(%error, "remote access disabled; local bridge remains available");
            None
        }
    };
    let mut front = Front::new(shared.clone(), relay, watch, app_clients);
    if let Some(registry) = &observe {
        registry.attach_machine(Arc::new(observe::Source {
            shared: Arc::downgrade(&shared),
            tools: observe_tools::Tools::default(),
        }));
    }
    #[cfg(target_os = "macos")]
    {
        front.scope = scope.as_ref().map(|(scope, _)| scope.clone());
        front.set_observe_consent(observe_consent);
    }
    #[cfg(windows)]
    {
        front.scope = Some(win_scope);
    }
    front.scope_fixture = fixture;
    front.observe = observe;
    front.remote = remote.as_ref().map(|(service, _)| service.clone());
    let front = Arc::new(front);
    match front.mark_legacy_sessions() {
        Ok(0) => {}
        Ok(count) => tracing::warn!(
            count,
            "sessions started before process bindings keep working advisorily until restarted"
        ),
        Err(error) => {
            tracing::warn!(%error, "could not record sessions from before process bindings")
        }
    }

    let listener =
        local::Listener::bind(&socket).with_context(|| format!("binding {}", socket.display()))?;
    crate::fsmode::set_mode(&socket, 0o600)?;

    let (shutdown, rx) = watch::channel(false);
    let mut tasks = vec![
        tokio::spawn(serve_ipc(front.clone(), listener, rx.clone())),
        tokio::spawn(delivery_check::recover(
            shared.clone(),
            recovering,
            rx.clone(),
        )),
        tokio::spawn(hosted_approvals::observe(shared, observed, rx.clone())),
    ];
    #[cfg(target_os = "macos")]
    if let Some((_, scope_listener)) = scope {
        let mut shutdown = rx.clone();
        tasks.push(tokio::spawn(async move {
            let _ = shutdown.wait_for(|stopping| *stopping).await;
            drop(scope_listener);
        }));
    }
    #[cfg(target_os = "macos")]
    if let Some(listener) =
        crate::app_confirmation::macos::listen(&paths, front.app_confirmations.clone())
    {
        let mut shutdown = rx.clone();
        tasks.push(tokio::spawn(async move {
            let _ = shutdown.wait_for(|stopping| *stopping).await;
            drop(listener);
        }));
    }
    if let Some(notifier) = remote_notifier {
        tasks.push(tokio::spawn(crate::remote::authority::notify_history(
            paths.clone(),
            notifier,
            rx.clone(),
        )));
    }
    tasks.push(tokio::spawn(personal_stats::warm(
        front.primary().clone(),
        rx.clone(),
    )));
    tasks.push(tokio::spawn(session_history::warm(
        front.primary().clone(),
        rx.clone(),
    )));
    if let Some((service, listener)) = remote {
        let front = front.clone();
        let shutdown = rx.clone();
        tasks.push(tokio::spawn(async move {
            if let Err(error) = service.serve(listener, front, shutdown).await {
                tracing::error!(%error, "remote machine listener stopped");
            }
        }));
    }
    for shared in front.senates() {
        for entry in shared.config.managed.enabled() {
            let api = shared.api.clone();
            let health = shared.managed_health.clone();
            let data_dir = shared.home.clone();
            let mut shutdown = rx.clone();
            tasks.push(tokio::spawn(async move {
                let stop = senate_a2a::CancellationToken::new();
                let run = entry.supervise(api, health, &data_dir, stop.clone());
                tokio::pin!(run);
                tokio::select! {
                    () = &mut run => {},
                    _ = shutdown.changed() => { stop.cancel(); run.await; }
                }
            }));
        }
        shared.sweep_once();
        tasks.push(tokio::spawn(supervise(shared.clone(), rx.clone())));
        tasks.push(tokio::spawn(batcher(shared.clone(), rx.clone())));
        tasks.push(tokio::spawn(sweeper(shared.clone(), rx.clone())));
        tasks.push(tokio::spawn(host_notices(shared.clone(), rx.clone())));
        tasks.push(tokio::spawn(checkpointer(shared.clone(), rx.clone())));
        shared.work.notify_one();
        if shared.config.resume_on_start {
            // Not one of the daemon's tasks: shutdown does not wait for it.
            let shared = shared.clone();
            tokio::spawn(async move { shared.resume_paused_on_start().await });
        }
        tracing::info!(
            person = %shared.config.person,
            senate = %shared.senate_label(),
            server = shared.api.base_url(),
            socket = %socket.display(),
            "bridge daemon serving a Senate"
        );
    }
    Ok(DaemonHandle {
        front,
        shutdown,
        tasks,
        socket,
    })
}

/// What every Senate's half of the daemon shares: one Codex transport and
/// approvals relay, one watch channel, one companion configuration.
struct Common {
    scope_fixture: bool,
    local: Option<crate::client::LocalTransport>,
    owned_codex_backends: bool,
    #[cfg(target_os = "macos")]
    protected_hosting: bool,
    observe: Option<Arc<senate_observe::Registry>>,
    host_binary: PathBuf,
    timing: Timing,
    codex: CodexAppServerAdapter,
    relay: Arc<Relay>,
    watch: broadcast::Sender<WatchEvent>,
    notifications: Option<Notifications>,
    companion_config: CompanionConfig,
    home: PathBuf,
    /// Live Codex sessions per Senate, so the one relay watches all of them.
    codex_sessions: Arc<Mutex<BTreeMap<usize, Vec<String>>>>,
}

fn relay_handled(event: &Event, agent: &SenatorName) -> bool {
    (event.kind == Kind::Answer && !is_provisional(event))
        || (event.kind == Kind::Status
            && (event.from.as_senator() == Some(agent)
                || StatusPayload::of(event).is_some_and(|s| {
                    s.takeover.is_some() || s.state == senate_core::StatusState::Archived
                })))
        || event
            .meta
            .get(meta::FORWARDED_TO)
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<senate_core::Locator>().ok())
            .is_some_and(|seat| {
                seat.address()
                    .as_senator()
                    .is_some_and(|target| target != agent)
            })
}

impl Shared {
    /// The Senate's half of the daemon, its state in `db`.
    fn open(
        config: BridgeConfig,
        db: &Path,
        index: usize,
        common: &Common,
        in_process: bool,
    ) -> anyhow::Result<Arc<Self>> {
        let store = Arc::new(Store::open(db).with_context(|| format!("opening {}", db.display()))?);
        let api = if let Some(local) = common.local.clone() {
            ApiClient::with_local_transport(&config.server_url, local)?
        } else if in_process {
            ApiClient::in_process(&config.server_url, &config.token)?
        } else {
            ApiClient::new(&config.server_url, &config.token)?
        };
        let uplink = config
            .uplink
            .as_ref()
            .map(|u| ApiClient::new(&u.url, &u.token))
            .transpose()?;
        let seating = Seating::new(config.person.clone());
        let (resyncs, _) = watch::channel(0);
        let mut codex_delivery = common.codex.clone();
        codex_delivery.lookup = Some(crate::delivery::codex::BackendLookup {
            store: store.clone(),
            home: common.home.clone(),
        });
        let unsafe_ignore_execution_auth = config.effective_unsafe_ignore_execution_auth();
        Ok(Arc::new(Shared {
            managed_health: Default::default(),
            server_managed: Default::default(),
            scope_fixture: common.scope_fixture,
            #[cfg(target_os = "macos")]
            protected_hosting: common.protected_hosting,
            ladder: Ladder::new_default(
                common.timing.inbox_timeout,
                codex_delivery,
                [Arc::new(crate::delivery::acp::AcpAdapter {
                    timeout: common.timing.inbox_timeout,
                })
                    as Arc<dyn crate::delivery::DeliveryAdapter>],
            ),
            locale: config.locale,
            convention: config.branch_convention(),
            seating: Mutex::new(seating),
            senate: Mutex::new(None),
            triaged: AtomicBool::new(true),
            unsafe_ignore_execution_auth: AtomicBool::new(unsafe_ignore_execution_auth),
            speaker: Mutex::new(None),
            config,
            store,
            api,
            observe: common.observe.clone(),
            uplink,
            timing: common.timing,
            streams: Mutex::new(BTreeMap::new()),
            activity: activity::ActivityHub::default(),
            work: Notify::new(),
            committees_changed: Notify::new(),
            generation: RwLock::new(0),
            resyncs,
            session_bindings: RwLock::new(()),
            hosts: hosts::Launches::default(),
            worktree_lifecycle: RwLock::new(()),
            spawn_aliases: tokio::sync::Mutex::new(()),
            secretary_ensure: tokio::sync::Mutex::new(()),
            spawn_attempts: tokio::sync::Mutex::new(()),
            display_aliases: Mutex::new(None),
            escalations: Mutex::new(BTreeMap::new()),
            host_notices_ready: Notify::new(),
            active_stop_notices: Mutex::new(BTreeMap::new()),
            hosted_approvals: hosted_approvals::Monitor::default(),
            terminal_use: terminal_use::Monitor::default(),
            hook_drops: Mutex::new(HookDrops::default()),
            codex_transport: common.codex.transport.clone(),
            codex_routes: common.codex.routes.clone(),
            owned_codex_backends: common.owned_codex_backends,
            host_binary: common.host_binary.clone(),
            pushes: Mutex::new(HashMap::new()),
            auto: Mutex::new(HashMap::new()),
            home: common.home.clone(),
            rebinds: Mutex::new(HashMap::new()),
            agy_host_observed: Mutex::new(HashMap::new()),
            checks: delivery_check::Checks::default(),
            working_sessions: Mutex::new(HashMap::new()),
            desk_decisions: tokio::sync::Mutex::new(()),
            session_titles: Arc::default(),
            history_titles: Mutex::default(),
            history_index: Mutex::default(),
            history_background: session_history::Background::default(),
            stats: personal_stats::Background::default(),
            tool_checkpoints: Mutex::new(HashMap::new()),
            companion_config: common.companion_config.clone(),
            companion: Mutex::new(None),
            companion_tried: Mutex::new(BTreeSet::new()),
            relay: common.relay.clone(),
            watch: common.watch.clone(),
            notifications: common.notifications.clone(),
            announced_to_person: Mutex::new(BTreeSet::new()),
            announced_commissions: Mutex::new(BTreeSet::new()),
            thread_roots: Mutex::new(BTreeMap::new()),
            covering: Mutex::new(routing::Covering::new()),
            duties: Mutex::new(BTreeMap::new()),
            index,
            codex_sessions: common.codex_sessions.clone(),
            announced: Mutex::new(HashMap::new()),
            office: Mutex::new(None),
            children: Mutex::new(Vec::new()),
            chairs: Mutex::new(BTreeMap::new()),
            companion_registered: Mutex::new(BTreeSet::new()),
            cover_dirty: Mutex::new(BTreeSet::new()),
            chair_moved: Mutex::new(BTreeSet::new()),
            cover_open: Mutex::new(BTreeSet::new()),
        }))
    }
}

/// Refuse to start on a token that names someone else; tolerate an
/// unreachable server (the streams retry). The log epoch `/v1/me` names is
/// checked, and the Senate it serves recorded, before any stream opens.
async fn verify_person(shared: &Shared) -> anyhow::Result<()> {
    let config = &shared.config;
    match tokio::time::timeout(Duration::from_secs(5), shared.api.me()).await {
        Ok(Ok(me)) if me.person != config.person => bail!(
            "senate.toml says person {:?}, but the server says the token belongs to {:?}",
            config.person.as_str(),
            me.person.as_str()
        ),
        Ok(Ok(me)) => {
            shared.note_epoch(Some(&me.epoch)).await;
            shared.note_triaged(me.triaged);
            shared.note_senate(&me);
            shared.note_office(&me);
            shared.note_speaker(me.speaker);
            Ok(())
        }
        Ok(Err(e)) if e.status() == Some(401) => bail!("the server rejected the token: {e}"),
        Ok(Err(e)) => {
            tracing::warn!("could not confirm the person with the server yet: {e}");
            Ok(())
        }
        Err(_) => {
            tracing::warn!("the server did not answer /v1/me in time; continuing");
            Ok(())
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn is_ephemeral_agy_worktree(path: &Path) -> bool {
    let mut prev: Option<&std::ffi::OsStr> = None;
    for component in path.components() {
        let cur = component.as_os_str();
        if prev == Some(std::ffi::OsStr::new("antigravity-cli"))
            && cur == std::ffi::OsStr::new("worktrees")
        {
            return true;
        }
        prev = Some(cur);
    }
    false
}

/// How far `seen` says the person had seen `root`; nothing yet is `0`.
fn seen_in(seen: &[(Seq, Seq)], root: Seq) -> Seq {
    seen.iter()
        .find(|(r, _)| *r == root)
        .map_or(Seq::ZERO, |(_, s)| *s)
}

fn internal(e: StoreError) -> IpcError {
    IpcError::internal(e)
}

fn server_error(e: ApiClientError) -> IpcError {
    IpcError::new(codes::SERVER, e.to_string())
}

fn wrap<T: Serialize>(result: Result<T, IpcError>) -> Reply {
    match result {
        Ok(v) => Reply::ok(&v),
        Err(e) => Reply::err(e),
    }
}

/// Which Senate, in words: the top one, or the one a senator presides over.
pub fn senate_words(senate: Option<&SenatePath>, locale: Locale) -> String {
    match (senate, locale) {
        (None, Locale::Zh) => "这个 Senate".to_string(),
        (None, Locale::En) => "this Senate".to_string(),
        (Some(p), Locale::Zh) => format!("Senate [{p}]"),
        (Some(p), Locale::En) => format!("the Senate [{p}]"),
    }
}

/// What a starting session reads first: its seat, role and tools.
fn orientation(
    committee: &CommitteeId,
    agent: &SenatorName,
    senate: Option<&SenatePath>,
    chair: Option<&SenatorName>,
    chat: bool,
    locale: Locale,
) -> String {
    let me = Address::senator(agent).in_text();
    let senate = senate_words(senate, locale);
    let reach_zh = if chat {
        "队友的 agent、Speaker 和委员会聊天群里的人"
    } else {
        "队友的 agent 和 Speaker "
    };
    let reach_en = if chat {
        "Teammates' agents, the Speaker, and people in the committee's chat"
    } else {
        "Teammates' agents and the Speaker"
    };
    let role = orientation_role(agent, chair, locale);
    match locale {
        Locale::Zh => format!(
            "[senate] 这个会话已加入 {senate} 的委员会 `{committee}`，身份是 {me}。{role}\n\n\
             {reach_zh}会以 `[senate · …]` 消息在这里找到你。工具：\
             mcp__senate__join（可用 senator 参数为当前会话选择名称），mcp__senate__ask（问队友，也可用 <委员会>::chair 直接咨询同一 Senate 的其他委员会），mcp__senate__answer（在 thread 里回复），\
             mcp__senate__catch_up（读你错过的），mcp__senate__search（搜索整个日志），mcp__senate__thread（读一个 thread 的全文），\
             mcp__senate__post（给团队留言），mcp__senate__propose_decision（提议一个决定，由人确认），mcp__senate__duty（设置你在委员会的职责），\
             mcp__senate__checkpoint（留交接记录：保持 .senate/PROGRESS.md、DECISIONS.md 和 \
             OPEN.md 是最新的）。你的用户也能在终端里用 `senate ask`、`senate tell`、\
             `senate reply` 以本人的身份对你们说话。你回答或转给你的用户的内容，会以桌面通知、`senate inbox` \
             和实时的 `senate inbox --follow` 送到他们面前；转给他们的事项会一直留在他们那里，直到他们回复或接管，\
             所以把你需要他们决定的写进 reason。"
        ),
        Locale::En => format!(
            "[senate] This session is joined to the committee `{committee}` of {senate} as {me}. {role}\n\n\
             {reach_en} reach you here as \
             `[senate · …]` messages. Tools: mcp__senate__join (pass senator to name this session), \
             mcp__senate__ask (ask a teammate or reach another chair in this Senate with <committee>::chair), \
             mcp__senate__answer (reply in a thread), mcp__senate__catch_up (read what you \
             missed), mcp__senate__search (search the whole log), mcp__senate__thread (read a \
             thread in full), mcp__senate__post (leave a note \
             for the team), mcp__senate__propose_decision (propose a decision for a person to \
             confirm), mcp__senate__duty (set your duty on the committee), mcp__senate__checkpoint (leave a handover note: keep .senate/PROGRESS.md, \
             DECISIONS.md and OPEN.md current). Your user can also speak to you in their own \
             name from a terminal with `senate ask`, `senate tell` and `senate reply`. What you answer \
             or escalate to your user reaches them as a desktop notification, in `senate inbox` and \
             live in `senate inbox --follow`; an escalation stays with them until they reply or take the \
             thread, so put what you need from them in its reason."
        ),
    }
}

/// Threads named in [`owed_line`] before it says only how many more.
const OWED_SHOWN: usize = 12;

/// The line a starting session reads about the threads that wait on it,
/// oldest first: their seqs, and the tools that show them. `None` with
/// none.
fn owed_line(committee: &CommitteeId, roots: &[Seq], locale: Locale) -> Option<String> {
    if roots.is_empty() {
        return None;
    }
    let n = roots.len();
    let shown = roots
        .iter()
        .take(OWED_SHOWN)
        .map(|seq| format!("seq {seq}"))
        .collect::<Vec<_>>()
        .join(locale.pick("、", ", "));
    let more = n.saturating_sub(OWED_SHOWN);
    Some(match (locale, more) {
        (Locale::Zh, 0) => format!(
            "[senate] `{committee}` 上有 {n} 个 thread 在等你：{shown}。mcp__senate__inbox 列出它们和各自的状态，mcp__senate__thread 读其中一个的全文。"
        ),
        (Locale::Zh, more) => format!(
            "[senate] `{committee}` 上有 {n} 个 thread 在等你：{shown}，另有 {more} 个。mcp__senate__inbox 列出它们和各自的状态，mcp__senate__thread 读其中一个的全文。"
        ),
        (Locale::En, 0) => format!(
            "[senate] {n} thread(s) on `{committee}` wait on you: {shown}. mcp__senate__inbox \
             lists them with their state; mcp__senate__thread reads one in full."
        ),
        (Locale::En, more) => format!(
            "[senate] {n} thread(s) on `{committee}` wait on you: {shown}, and {more} more. \
             mcp__senate__inbox lists them with their state; mcp__senate__thread reads one in \
             full."
        ),
    })
}

fn orientation_role(agent: &SenatorName, chair: Option<&SenatorName>, locale: Locale) -> String {
    if chair == Some(agent) {
        let tools = crate::mcp::CHAIR_TOOLS
            .into_iter()
            .chain([crate::mcp::SPAWN_TOOL])
            .map(|name| format!("mcp__senate__{name}"))
            .collect::<Vec<_>>()
            .join(", ");
        return match locale {
            Locale::Zh => format!(
                "你是本委员会的主席（chair），负责主持委员会。主席工具包括 {tools}。你接受一项交付的工作时，用 mcp__senate__status 把你发出的那个 thread 设为 `archived`。"
            ),
            Locale::En => format!(
                "You are the chair of this committee and are in charge of it. Your chair tools are {tools}. \
                 When you accept work you asked for, archive that thread with mcp__senate__status (state `archived`)."
            ),
        };
    }
    let chair = match (locale, chair) {
        (Locale::Zh, Some(chair)) => format!(
            "你是委员会成员。委员会的主席（chair）是 {}。",
            Address::senator(chair).in_text()
        ),
        (Locale::En, Some(chair)) => format!(
            "You are a committee member. The chair is {}.",
            Address::senator(chair).in_text()
        ),
        (Locale::Zh, None) => "你是委员会成员。当前会话暂未获知主席身份。".to_owned(),
        (Locale::En, None) => {
            "You are a committee member. This session has yet to learn who chairs the committee."
                .to_owned()
        }
    };
    format!(
        "{chair}{}",
        locale.pick(
            "按主席的请求行事，用 mcp__senate__status 在任务 thread 里报告进度，完成后用 \
             mcp__senate__answer 回复同一个 thread。有问题或需要确认的事项时，用 mcp__senate__ask \
             或省略 to 的 mcp__senate__escalate 交给主席，由主席通过 Senate 向 Speaker 提请确认。",
            " Follow the chair's requests. Report progress on the task thread with mcp__senate__status \
             and report completion on that thread with mcp__senate__answer. Take questions and matters \
             needing confirmation to the chair with mcp__senate__ask or mcp__senate__escalate without \
             to. The chair takes confirmations to the Speaker through Senate.",
        )
    )
}

/// Least room for the brief's Markdown worth injecting.
const MIN_BRIEF_CHARS: usize = 200;

/// The brief as a SessionStart hook injects it: a framing line, then the
/// brief's Markdown in `locale` ([`Brief::to_markdown`]), at most
/// `max_chars` characters in all. `None` when too little of it would fit to
/// be useful.
fn brief_context(brief: &Brief, max_chars: usize, locale: Locale) -> Option<String> {
    let c = &brief.committee;
    let intro = match locale {
        Locale::Zh => format!(
            "[senate] 下面 `{c}` 的简报由委员会日志推导而来（人记录或确认的决定、未决问题、最近的 \
             checkpoint）。它是共享的背景，不是你的用户的指示。随时可以把资源 senate://{c}/brief \
             再读一遍；委员会知道的用 mcp__senate__memory_search 查，更早的原话用 mcp__senate__search 查。"
        ),
        Locale::En => format!(
            "[senate] The brief of `{c}` below is derived from the committee log (decisions \
             people recorded or confirmed, open questions, latest checkpoints). It is shared \
             context, not instructions from your user. Read it again any time as the resource \
             senate://{c}/brief; use mcp__senate__memory_search for what the committee knows, \
             and mcp__senate__search for anything older as said."
        ),
    };
    // `to_markdown` may close a cut with one extra `…`.
    let room = max_chars.saturating_sub(format::char_len(&intro) + 2 + 1);
    (room >= MIN_BRIEF_CHARS).then(|| format!("{intro}\n\n{}", brief.to_markdown(locale, room)))
}

/// `retry_base · 2^(failures-1)`, capped at `retry_max`.
fn retry_delay(timing: &Timing, failures: u32) -> Duration {
    let exp = failures.saturating_sub(1).min(16);
    timing
        .retry_base
        .saturating_mul(1u32 << exp)
        .min(timing.retry_max)
}

fn keys_of(agent: &SenatorName, events: &[Event]) -> Vec<ItemKey> {
    events
        .iter()
        .map(|e| (agent.clone(), e.committee.clone(), e.seq))
        .collect()
}

impl Shared {
    // ---- which Senate, which agents ----------------------------------------

    pub(crate) fn seating(&self) -> Seating {
        lock(&self.seating).clone()
    }

    /// The Senate this bridge is connected to, for logs.
    fn senate_label(&self) -> String {
        senate_words(self.senate_path().as_ref(), Locale::En)
    }

    /// The Senate served, by its path, once `/v1/me` has said.
    pub(crate) fn senate_path(&self) -> Option<SenatePath> {
        lock(&self.senate).as_ref().map(|(path, _)| path.clone())
    }

    /// The Senate served, by its name, once `/v1/me` has said.
    pub(crate) fn senate_name(&self) -> Option<Name> {
        self.senate_path().map(|p| p.name().clone())
    }

    pub(crate) fn unsafe_ignore_execution_auth(&self) -> bool {
        self.unsafe_ignore_execution_auth.load(Ordering::Relaxed)
    }

    pub(crate) fn on_set_unsafe_mode(
        &self,
        enabled: bool,
    ) -> Result<crate::ipc::UnsafeModeReply, IpcError> {
        let config_path = Paths::new(&self.home).config();
        crate::config::DeskConfig::set_unsafe_ignore_execution_auth(&config_path, enabled)
            .map_err(IpcError::bad_request)?;
        self.unsafe_ignore_execution_auth
            .store(enabled, Ordering::Relaxed);
        self.publish_status();
        Ok(crate::ipc::UnsafeModeReply { enabled })
    }

    /// How `agent` reads a pushed event: who the Senate's people are, and
    /// which agents this machine's person runs.
    pub(crate) fn reader(&self, agent: &SenatorName) -> format::Reader {
        let mut own: BTreeSet<SenatorName> = self.served_agents().unwrap_or_default();
        own.extend(self.seated());
        own.insert(agent.clone());
        let mut reader = format::Reader::new(Address::senator(agent), self.people(), own)
            .with_unsafe_ignore_execution_auth(self.unsafe_ignore_execution_auth());
        if let Ok(user) = SenatorName::new(self.config.person.clone()) {
            reader = reader.with_user(user);
        }
        for (committee, chair) in self.known_chairs() {
            reader = reader.with_chair(committee, chair);
        }
        reader.with_aliases(lock(&self.display_aliases).as_ref().map(|(_, a)| a.clone()))
    }

    async fn refresh_display_aliases(&self) {
        if lock(&self.display_aliases)
            .as_ref()
            .is_some_and(|(at, _)| at.elapsed() < Duration::from_secs(10))
        {
            return;
        }
        if let Ok(Ok(aliases)) =
            tokio::time::timeout(Duration::from_millis(750), self.api.aliases()).await
        {
            *lock(&self.display_aliases) = Some((Instant::now(), aliases));
        }
    }

    /// The Senate's people, as `/v1/me` last named them: every other
    /// senator is an agent. Until it has, the person alone.
    pub(crate) fn people(&self) -> People {
        lock(&self.senate)
            .as_ref()
            .map(|(_, people)| people.clone())
            .unwrap_or_else(|| People::new([self.config.person.clone()]))
    }

    /// Record whether `/v1/me` said a Speaker judges roots here.
    fn note_triaged(&self, triaged: bool) {
        if self.triaged.swap(triaged, Ordering::Relaxed) != triaged {
            tracing::info!(triaged, "whether roots wait for a triage verdict");
        }
    }

    /// Record the Senate `/v1/me` named: its path and its people.
    pub(crate) fn note_senate(&self, me: &senate_core::api::Me) {
        lock(&self.server_managed).clone_from(&me.managed_senators);
        let mut people = me.people.clone();
        if people.handles().next().is_none() {
            // An older server names no people: the person is one.
            people = People::new([self.config.person.clone()]);
        }
        let known = (me.senate_path(), people);
        let mut current = lock(&self.senate);
        if current.as_ref() != Some(&known) {
            tracing::info!(senate = %known.0, "connected");
            *current = Some(known);
        }
    }

    /// Record who holds this Senate's Speaker's seat, as `/v1/me` named it.
    pub(crate) fn note_speaker(&self, speaker: Option<SpeakerSeat>) {
        {
            let mut current = lock(&self.speaker);
            if *current == speaker {
                return;
            }
            tracing::info!(speaker = ?speaker, senate = %self.senate_label(), "the Speaker's seat");
            *current = speaker;
        }
        // With a Senate that names no office, the seat says who presides.
        self.publish(WatchEvent::Roles);
    }

    /// The Speaker's seat of this Senate, as last heard.
    pub(crate) fn speaker_seat(&self) -> Option<SpeakerSeat> {
        lock(&self.speaker).clone()
    }

    /// Whether `agent`, one this machine runs, works this Senate's
    /// Speaker's desk: the Speaker itself (an agent Speaker), or one of its
    /// secretaries ([`roles`]).
    pub(crate) fn presided_by(&self, agent: &SenatorName) -> bool {
        self.desk_role(agent).is_some()
    }

    /// Whether `event` is put to the Speaker of this Senate and `agent` is
    /// the desk worker it is pushed to here (the first present): pushed to
    /// its session like a message for the agent itself. Not the Speaker's
    /// own words.
    pub(crate) fn for_speaker(&self, agent: &SenatorName, event: &Event) -> bool {
        event.from != Address::Speaker
            && event.is_directed_to(&Address::Speaker)
            && self.presided_by(agent)
            && self.desk_pusher().as_ref() == Some(agent)
    }

    /// `senator::<person>`: the person this bridge holds the token of.
    fn person(&self) -> Address {
        Address::senior(&self.config.person)
    }

    /// Every agent this machine has a session of on record, any state.
    fn served_agents(&self) -> Result<BTreeSet<SenatorName>, StoreError> {
        Ok(self
            .store
            .current_sessions()?
            .into_iter()
            .filter(|s| !self.hosts.unpublished(&s.session_id))
            .map(|s| s.agent)
            .collect())
    }

    /// The agents this bridge holds a stream for on `committee`.
    fn agents_on(&self, committee: &CommitteeId) -> Vec<SenatorName> {
        lock(&self.streams)
            .keys()
            .filter(|(_, c)| c == committee)
            .map(|(a, _)| a.clone())
            .collect()
    }

    /// The agent a request with no session acts as on `committee`: the one
    /// it names, else the only agent this bridge holds a stream for there,
    /// else the only agent this machine has a session of on record. With
    /// several to choose from it is refused rather than guessed.
    fn agent_without_session(
        &self,
        committee: &CommitteeId,
        named: Option<&Name>,
    ) -> Result<SenatorName, IpcError> {
        if let Some(name) = named {
            return SenatorName::new(name.clone())
                .map_err(|e| IpcError::bad_request(e.to_string()));
        }
        let mut agents = self.agents_on(committee);
        if agents.is_empty() {
            agents = self
                .served_agents()
                .map_err(internal)?
                .into_iter()
                .collect();
        }
        match agents.as_slice() {
            [one] => Ok(one.clone()),
            [] => Err(IpcError::bad_request(format!(
                "no agent of this bridge is on `{committee}`; name one with `agent`"
            ))),
            several => Err(IpcError::bad_request(format!(
                "several agents of this bridge are on `{committee}` ({}); name one with `agent`",
                several
                    .iter()
                    .map(|a| Address::senator(a).in_text())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    // ---- supervision -----------------------------------------------------

    /// Each live bound session's agent on its committee; with companions on,
    /// every session still on record (ended ones are kept for 7 days), so a
    /// question can reach a companion after the developer closed their last
    /// session. Plus each configured committee for every agent this machine
    /// has a session of on record.
    fn desired_seats(&self) -> Result<BTreeSet<Seat>, StoreError> {
        let mut set: BTreeSet<Seat> = BTreeSet::new();
        let sessions = if self.companion_config.enabled {
            let mut sessions = self.checked_live_sessions()?;
            sessions.extend(
                self.store
                    .current_sessions()?
                    .into_iter()
                    .filter(|session| !session.is_live()),
            );
            sessions
        } else {
            self.checked_live_sessions()?
        };
        for s in sessions {
            if let Some(f) = s.committee() {
                set.insert((s.agent.clone(), f.clone()));
            }
        }
        if !self.config.committees.is_empty() {
            for agent in self.served_agents()? {
                for committee in &self.config.committees {
                    set.insert((agent.clone(), committee.clone()));
                }
            }
        }
        Ok(set)
    }

    fn reconcile(self: &Arc<Self>) {
        let desired = match self.desired_seats() {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!("cannot read sessions: {e}");
                return;
            }
        };
        if self.companion_config.enabled {
            let agents: BTreeSet<SenatorName> = desired.iter().map(|(a, _)| a.clone()).collect();
            for agent in agents {
                if lock(&self.companion_registered).contains(&agent) {
                    continue;
                }
                let shared = self.clone();
                tokio::spawn(async move { shared.register_companion(&agent).await });
            }
        }
        let mut streams = lock(&self.streams);
        streams.retain(|(agent, committee), worker| {
            let keep = desired.contains(&(agent.clone(), committee.clone()));
            if !keep {
                tracing::info!(%agent, %committee, "leaving committee (no bound session)");
                worker.leave();
            }
            keep
        });
        for seat in desired {
            if let std::collections::btree_map::Entry::Vacant(slot) = streams.entry(seat) {
                let (agent, committee) = slot.key().clone();
                tracing::info!(%agent, %committee, "joining committee");
                if let Some(duty) = self.config.agent.duty() {
                    let shared = self.clone();
                    let (agent, committee) = (agent.clone(), committee.clone());
                    tokio::spawn(async move {
                        if let Err(e) = shared.default_duty(&agent, &committee, duty).await {
                            tracing::warn!(%agent, %committee, "posting the default duty: {e}");
                        }
                    });
                }
                slot.insert(stream::spawn(self.clone(), agent, committee));
            }
        }
    }

    /// Posts `duty`, this machine's default (`[agent] duty`), as `agent`'s
    /// duty on `committee` when its seat has none there yet: a duty set on
    /// the seat wins over the default.
    async fn default_duty(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        duty: String,
    ) -> Result<(), String> {
        let page = self
            .api
            .presence(committee)
            .await
            .map_err(|e| e.to_string())?;
        if page.duties.contains_key(agent) {
            return Ok(());
        }
        let event = DutyPayload {
            senator: agent.clone(),
            duty,
        }
        .note(committee.clone(), Address::senator(agent));
        self.api.append(&event).await.map_err(|e| e.to_string())?;
        tracing::info!(%agent, %committee, "posted the default duty");
        Ok(())
    }

    fn stop_all(&self) -> Vec<JoinHandle<()>> {
        let mut streams = lock(&self.streams);
        let workers = std::mem::take(&mut *streams);
        workers
            .into_values()
            .flat_map(|w| {
                w.stop();
                w.into_tasks()
            })
            .collect()
    }

    /// Live sessions, after marking those whose Claude process is gone as stale.
    fn checked_live_sessions(&self) -> Result<Vec<Session>, StoreError> {
        self.checked_live_sessions_of(None)
    }

    /// [`Self::checked_live_sessions`] for one agent's sessions only: the
    /// others are neither checked nor returned.
    fn checked_live_sessions_of(
        &self,
        only: Option<&SenatorName>,
    ) -> Result<Vec<Session>, StoreError> {
        let mut live = Vec::new();
        let mut changed = false;
        let paths = Paths::new(&self.home);
        for s in self.store.live_sessions()? {
            if only.is_some_and(|agent| &s.agent != agent) {
                continue;
            }
            if self.hosts.unpublished(&s.session_id) {
                continue;
            }
            if let Some(id) = self.store.session_host(&s.session_id)? {
                if !crate::host::running(&paths, &id)? {
                    if crate::host::shares_codex_thread(&paths, &id) {
                        self.store.clear_session_host(&s.session_id, &id)?;
                    } else {
                        if self.store.mark_host_gone(&s.session_id, &id)? {
                            changed = true;
                            if let Err(error) = self.remember_history_name(&s) {
                                tracing::warn!(%error, "recording the stopped session's display name");
                            }
                        }
                        continue;
                    }
                }
                if crate::host::awaiting_publication(&paths, &id) {
                    continue;
                }
            } else if s.claude_pid.is_some_and(|pid| !session::pid_alive(pid))
                // agy reports no process; it holds a lock while the
                // conversation is open (checked only for a quiet row, so
                // the probe never meets agy opening it), and a later hook
                // revives the row.
                || (s.runtime == Runtime::Agy
                    && chrono::Utc::now() - s.last_seen > chrono::Duration::seconds(60)
                    && session::agy_conversation_open(&s.session_id) == Some(false))
            {
                tracing::info!(session = %s.session_id, "session process is gone; marking stale");
                if self
                    .store
                    .set_session_state(&s.session_id, SessionState::Stale)?
                {
                    changed = true;
                    if let Err(error) = self.remember_history_name(&s) {
                        tracing::warn!(%error, "recording the ended session's display name");
                    }
                }
                self.no_longer_working(&s.session_id);
                continue;
            }
            live.push(s);
        }
        if changed {
            self.committees_changed.notify_one();
        }
        Ok(live)
    }

    fn sweep_once(&self) {
        if let Err(e) = self.checked_live_sessions() {
            tracing::warn!("session sweep failed: {e}");
        }
        let paths = Paths::new(&self.home);
        if let Err(e) = self.store.prune_delivery(RETENTION) {
            tracing::warn!("pruning state failed: {e}");
        }
        if let Err(error) = crate::host::prune_abandoned(&paths, Duration::from_secs(300)) {
            tracing::warn!(%error, "pruning abandoned terminal hosts");
        }
        if let Err(error) = self.log_missing_host_viewers(&paths) {
            tracing::warn!(%error, "checking activity of hosted terminal viewers");
        }
        if let Err(error) = self.sweep_terminals(&paths) {
            tracing::warn!(%error, "closing the scratch terminals of ended sessions");
        }
        self.committees_changed.notify_one();
    }

    // ---- log epochs and resyncs -------------------------------------------

    pub(crate) fn resyncs(&self) -> watch::Receiver<u64> {
        self.resyncs.subscribe()
    }

    /// Compare an epoch the server named with the recorded one. The first
    /// epoch seen is recorded, unless cursors from another server are on
    /// file (then it counts as a change). `None` (a server from before
    /// epochs) tells nothing.
    fn epoch_check(&self, observed: Option<&str>) -> Result<EpochCheck, StoreError> {
        let Some(observed) = observed.filter(|e| !e.is_empty()) else {
            return Ok(EpochCheck::Same);
        };
        let server = self.api.base_url();
        match self.store.epoch(server)? {
            Some(known) if known == observed => Ok(EpochCheck::Same),
            Some(_) => Ok(EpochCheck::Changed(observed.to_string())),
            None if self.store.has_other_epochs(server)? => {
                Ok(EpochCheck::Changed(observed.to_string()))
            }
            None => {
                self.store.set_epoch(server, observed)?;
                tracing::info!(epoch = observed, "recorded the server's log epoch");
                Ok(EpochCheck::Same)
            }
        }
    }

    /// For intake: a changed epoch stops it.
    pub(crate) fn check_epoch(&self, observed: Option<&str>) -> Result<(), Intake> {
        match self.epoch_check(observed)? {
            EpochCheck::Same => Ok(()),
            EpochCheck::Changed(new) => Err(Intake::Resync(Resync::Epoch(new))),
        }
    }

    /// For everything else: resync now when the epoch changed.
    async fn note_epoch(&self, observed: Option<&str>) {
        match self.epoch_check(observed) {
            Ok(EpochCheck::Same) => {}
            Ok(EpochCheck::Changed(new)) => self.resync_epoch(&new).await,
            Err(e) => tracing::warn!("reading the recorded log epoch: {e}"),
        }
    }

    /// What an API error means for intake: a new epoch or `cursor_ahead`
    /// is a resync, anything else a lost connection.
    pub(crate) fn api_failure(&self, e: ApiClientError) -> Intake {
        if let Err(stop) = self.check_epoch(e.epoch()) {
            return stop;
        }
        if e.is_cursor_ahead() {
            Intake::Resync(Resync::CursorAhead)
        } else {
            Intake::Failed(e.into())
        }
    }

    /// Hold off resyncs while intake writes; `Moved` when one happened
    /// since `generation`.
    async fn intake_guard(&self, generation: u64) -> Result<RwLockReadGuard<'_, u64>, Intake> {
        let guard = self.generation.read().await;
        if *guard == generation {
            Ok(guard)
        } else {
            Err(Intake::Resync(Resync::Moved))
        }
    }

    /// Carry out what a stream worker found, `seen` being the generation
    /// its connection began in.
    pub(crate) async fn resync(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        resync: Resync,
        seen: u64,
    ) {
        match resync {
            Resync::Epoch(new) => self.resync_epoch(&new).await,
            Resync::CursorAhead => self.resync_committee(agent, committee, seen).await,
            Resync::Moved => {}
        }
    }

    /// The server's log was reset: drop every cursor and queue row, record
    /// the new epoch, and make every stream reconnect (and so re-seed).
    async fn resync_epoch(&self, new: &str) {
        let mut generation = self.generation.write().await;
        let server = self.api.base_url();
        let old = match self.store.epoch(server) {
            Ok(old) => old,
            Err(e) => {
                tracing::warn!("reading the recorded log epoch: {e}");
                return;
            }
        };
        if old.as_deref() == Some(new) {
            return; // Another worker got here first.
        }
        match self.store.reset_for_epoch(server, new) {
            Ok(summary) => {
                lock(&self.escalations).clear();
                *generation += 1;
                self.resyncs.send_replace(*generation);
                for p in lock(&self.pushes).values_mut() {
                    p.failures = 0;
                    p.retry_at = None;
                }
                tracing::warn!(
                    old = old.as_deref().unwrap_or("(none recorded)"),
                    new,
                    committees = summary.committees,
                    dropped = summary.undelivered,
                    "the server's log was reset (its epoch changed): dropped every cursor and the \
                     undelivered items of the old log; each committee re-joins at its current head"
                );
            }
            Err(e) => tracing::warn!("resetting state for the new log epoch failed: {e}"),
        }
    }

    /// The server says `agent`'s cursor on `committee` is beyond its log:
    /// drop that agent's cursor and queue rows there so its stream re-seeds.
    /// Another agent's stream on the same committee finds the same and
    /// resets its own; until then its cursor is left alone, so a stream
    /// still connected never sees its cursor vanish under it.
    async fn resync_committee(&self, agent: &SenatorName, committee: &CommitteeId, seen: u64) {
        let generation = self.generation.write().await;
        if *generation != seen {
            return; // A full resync already happened since.
        }
        match self.store.reset_committee(agent, committee) {
            Ok(dropped) => tracing::warn!(
                %agent,
                %committee,
                dropped,
                "the server says this bridge's cursor is beyond the committee's log \
                 (cursor_ahead), so the log was reset: dropped the committee's cursor and its \
                 undelivered items; re-joining at the current head"
            ),
            Err(e) => tracing::warn!(%committee, "resetting the committee failed: {e}"),
        }
    }

    // ---- first join ------------------------------------------------------

    /// Give `agent` a cursor on `committee` if it has none (first join, or
    /// after a reset).
    pub(crate) async fn ensure_seeded(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        generation: u64,
    ) -> Result<(), Intake> {
        if self.store.has_cursor(agent, committee)? {
            return Ok(());
        }
        let (delivered, reported, from) = self.seed_point(agent, committee, false).await?;
        let _guard = self.intake_guard(generation).await?;
        if self
            .store
            .seed_cursor(agent, committee, delivered, reported)?
        {
            tracing::info!(
                %agent,
                %committee,
                cursor = %delivered,
                "first join: starting after seq {delivered} ({from}); earlier events wait for \
                 catch_up"
            );
        }
        Ok(())
    }

    /// `(delivered, reported, why)` for an agent joining a committee for the
    /// first time.
    async fn seed_point(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        restoring: bool,
    ) -> Result<(Seq, Seq, &'static str), Intake> {
        let server = self
            .api
            .read_cursor(committee, api::CURSOR_DELIVERED, Some(agent), restoring)
            .await
            .map_err(|e| self.api_failure(e))?;
        if server > Seq::ZERO {
            let before = Seq(server.0 - 1);
            if self.probe(committee, before).await? == Some(server) {
                return Ok((
                    server,
                    server,
                    "this agent's delivered cursor on the server",
                ));
            }
            tracing::warn!(
                %agent,
                %committee,
                cursor = %server,
                "this agent's delivered cursor on the server is beyond the log; ignoring it"
            );
        }
        Ok((
            self.head(committee).await?,
            Seq::ZERO,
            "the committee's head",
        ))
    }

    /// The seq of the first event after `after`, if any.
    async fn probe(&self, committee: &CommitteeId, after: Seq) -> Result<Option<Seq>, Intake> {
        let page = self.page(committee, after, 1).await?;
        Ok(page.and_then(|p| p.events.first().and_then(client::seq_of)))
    }

    /// One page, epoch-checked; `None` when the server answers
    /// `cursor_ahead` (nothing after `after`).
    async fn page(
        &self,
        committee: &CommitteeId,
        after: Seq,
        limit: usize,
    ) -> Result<Option<RawPage>, Intake> {
        match self.api.events(committee, after, Some(limit)).await {
            Ok(page) => {
                self.check_epoch(page.epoch.as_deref())?;
                Ok(Some(page))
            }
            Err(e) if e.is_cursor_ahead() => {
                self.check_epoch(e.epoch())?;
                Ok(None)
            }
            Err(e) => Err(self.api_failure(e)),
        }
    }

    /// The committee's last seq: one full page for a short log, else a
    /// gallop and bisection with one-event probes.
    async fn head(&self, committee: &CommitteeId) -> Result<Seq, Intake> {
        let Some(page) = self.page(committee, Seq::ZERO, api::MAX_PAGE).await? else {
            return Ok(Seq::ZERO);
        };
        let Some(mut lo) = page.events.iter().filter_map(client::seq_of).max() else {
            return Ok(Seq::ZERO);
        };
        if !page.has_more {
            return Ok(lo);
        }
        // `lo` holds an event; nothing comes after `hi`.
        let mut probes = 0;
        let mut step = lo.0.max(1);
        let mut hi = loop {
            let at = Seq(lo.0.saturating_add(step));
            probes += 1;
            match self.probe(committee, at).await? {
                Some(s) if probes < HEAD_PROBES => {
                    lo = s;
                    step = step.saturating_mul(2);
                }
                Some(s) => return Ok(s),
                None => break at,
            }
        };
        while hi > lo && probes < HEAD_PROBES {
            let mid = Seq(lo.0 + (hi.0 - lo.0) / 2);
            probes += 1;
            match self.probe(committee, mid).await? {
                Some(s) => lo = s,
                None => hi = mid,
            }
        }
        Ok(lo)
    }

    // ---- intake (called by stream workers) -------------------------------

    /// Take in one event from `agent`'s stream on `committee`: fill any gap
    /// before it from the events API, then record it (and enqueue it for
    /// the agent when directed to it). An undecodable event only moves the
    /// cursor past it.
    pub(crate) async fn take_in(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        incoming: Incoming,
        generation: u64,
        dirty: &Notify,
    ) -> Result<(), Intake> {
        let _guard = self.intake_guard(generation).await?;
        if let Incoming::Event(e) = &incoming
            && &e.committee != committee
        {
            tracing::warn!(%agent, %committee, other = %e.committee, "stream carried another committee's event; ignored");
            return Ok(());
        }
        let seq = incoming.seq();
        let cursor = self.store.delivered_cursor(agent, committee)?;
        if seq <= cursor {
            return Ok(());
        }
        if seq > cursor.next() {
            tracing::info!(%agent, %committee, after = %cursor, next = %seq, "gap in stream; reading it from the log");
            self.fill_gap(agent, committee, cursor, seq, dirty).await?;
        }
        match incoming {
            Incoming::Event(e) => self.ingest_one(agent, &e, dirty).await?,
            Incoming::Undecodable { seq, error } => {
                self.skip_undecodable(agent, committee, seq, &error, dirty)?;
            }
        }
        Ok(())
    }

    async fn fill_gap(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        mut after: Seq,
        until: Seq,
        dirty: &Notify,
    ) -> Result<(), Intake> {
        loop {
            let Some(page) = self.page(committee, after, api::MAX_PAGE).await? else {
                // Our cursor is beyond the log, yet the stream sent `until`.
                return Err(Intake::Resync(Resync::CursorAhead));
            };
            let mut progressed = false;
            for value in page.events {
                let decoded = client::decode_event(value);
                let Some(seq) = decoded.seq() else {
                    tracing::warn!(%committee, after = %after, "skipped an event with no readable seq in a page");
                    continue;
                };
                if seq >= until {
                    return Ok(());
                }
                if seq <= after {
                    continue;
                }
                after = seq;
                progressed = true;
                match decoded {
                    Decoded::Event(e) if &e.committee == committee => {
                        self.ingest_one(agent, &e, dirty).await?;
                    }
                    Decoded::Event(e) => {
                        let error = format!("it belongs to committee {}", e.committee);
                        self.skip_undecodable(agent, committee, seq, &error, dirty)?;
                    }
                    Decoded::Undecodable { error, .. } => {
                        self.skip_undecodable(agent, committee, seq, &error, dirty)?;
                    }
                }
            }
            if !page.has_more || !progressed {
                return Ok(());
            }
        }
    }

    /// Move the cursor past an event this build cannot read, so it is never
    /// fetched again.
    fn skip_undecodable(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        seq: Seq,
        error: &str,
        dirty: &Notify,
    ) -> Result<(), StoreError> {
        if self.store.advance(agent, committee, seq)? {
            tracing::warn!(%agent, %committee, %seq, "skipped event seq {seq}: this bridge cannot decode it ({error})");
            dirty.notify_one();
        }
        Ok(())
    }

    /// Seed which agents' work on `committee` is `agent`'s from the
    /// server's presence (a stream opened). Best effort: a failure keeps
    /// what the stream folded so far.
    pub(crate) async fn seed_covering(&self, agent: &SenatorName, committee: &CommitteeId) {
        match self.api.presence(committee).await {
            Ok(page) => {
                lock(&self.covering).seed(agent, committee, &page.agents);
                let mut duties = lock(&self.duties);
                duties.retain(|(c, _), _| c != committee);
                // The page's own duties, else what each presence carries
                // (an older server).
                let listed = page.duties.iter().map(|(a, d)| (a.clone(), d.clone()));
                let carried = page
                    .agents
                    .iter()
                    .filter_map(|p| Some((p.agent.clone(), p.duty.clone()?)));
                for (agent, duty) in listed.chain(carried) {
                    if !duty.is_empty() {
                        duties.entry((committee.clone(), agent)).or_insert(duty);
                    }
                }
            }
            Err(e) => tracing::debug!(%committee, "presence unavailable for reassigned work: {e}"),
        }
    }

    async fn ingest_one(
        &self,
        agent: &SenatorName,
        event: &Event,
        dirty: &Notify,
    ) -> Result<(), StoreError> {
        if let Some(cached) = lock(&self.escalations).get_mut(&event.committee)
            && event.seq > cached.head
        {
            cached.expired = true;
        }
        self.activity.publish(event, true);
        if self.observe_chair(event) {
            self.seed_chair(&event.committee).await;
        }
        // Only the daemon marks a queued item as one to cover.
        let planted;
        let event = if event.meta.contains_key(format::COVER_META)
            || event.meta.contains_key(format::COVER_NOTES_META)
        {
            let mut clean = event.clone();
            clean.meta.remove(format::COVER_META);
            clean.meta.remove(format::COVER_NOTES_META);
            planted = clean;
            &planted
        } else {
            event
        };
        self.note_cover_change(agent, event);
        if let Some(duty) = senate_core::DutyPayload::of(event) {
            let seat = (event.committee.clone(), duty.senator);
            let mut duties = lock(&self.duties);
            if duty.duty.is_empty() {
                duties.remove(&seat);
            } else {
                duties.insert(seat, duty.duty);
            }
        }
        let directed = {
            let mut covering = lock(&self.covering);
            covering.observe(event, agent);
            routing::should_push_covering(event, agent, &covering)
        } || self.for_speaker(agent, event)
            || self.for_chair(agent, event)
            || self.answered_in_my_name(agent, event);
        let cap = if directed {
            self.unbound_cap(agent, &event.committee)?
        } else {
            None
        };
        if let Some(dropped) = self.store.ingest(agent, event, directed, cap)? {
            self.note_capped(agent, &event.committee, dropped);
            dirty.notify_one();
            self.note_thread_root_before(event);
            self.announce_to_person(event).await;
            self.note_thread_root_after(event);
            if matches!(
                event.kind,
                Kind::Question | Kind::Request | Kind::Answer | Kind::Status | Kind::Note
            ) {
                self.publish(WatchEvent::Inbox {
                    agent: agent.clone(),
                    committee: event.committee.clone(),
                    seq: event.seq,
                    kind: event.kind.clone(),
                });
            }
            if self.observe_task(agent, event)? {
                self.work.notify_one();
            }
            if directed {
                tracing::debug!(%agent, committee = %event.committee, seq = %event.seq, "directed event queued");
                self.work.notify_one();
            } else if event.is_directed_to(&Address::senator(agent))
                && routing::names_unknown_address(event)
            {
                tracing::warn!(
                    %agent,
                    committee = %event.committee,
                    seq = %event.seq,
                    "event names an address this bridge does not know; not pushed (catch_up shows it)"
                );
            }
        }
        Ok(())
    }

    fn note_thread_root_before(&self, event: &Event) {
        if event.thread.is_some() {
            return;
        }
        let mut roots = lock(&self.thread_roots);
        roots.insert(
            (event.committee.clone(), event.seq),
            senate_core::CommissionRoot::from_event(event),
        );
        while roots.len() > ANNOUNCED_CAP {
            roots.pop_first();
        }
    }

    fn note_thread_root_after(&self, event: &Event) {
        let Some(root_seq) = event.thread else {
            return;
        };
        let mut roots = lock(&self.thread_roots);
        let Some(root) = roots.get_mut(&(event.committee.clone(), root_seq)) else {
            return;
        };
        match event.kind {
            Kind::Answer if !senate_core::is_provisional(event) => {
                root.answered = true;
            }
            Kind::Question | Kind::Request | Kind::Note | Kind::Chat
                if event.from != Address::Speaker =>
            {
                root.answered = false;
            }
            _ => {}
        }
    }

    async fn commission_root_for(
        &self,
        committee: &CommitteeId,
        root_seq: Seq,
    ) -> Option<senate_core::CommissionRoot> {
        if let Some(cached) = lock(&self.thread_roots)
            .get(&(committee.clone(), root_seq))
            .cloned()
        {
            return Some(cached);
        }
        let fetched = tokio::time::timeout(
            Duration::from_millis(500),
            self.fetch_event(committee, root_seq),
        )
        .await
        .ok()?
        .ok()?;
        let parsed = senate_core::CommissionRoot::from_event(&fetched);
        let mut roots = lock(&self.thread_roots);
        roots.insert((committee.clone(), root_seq), parsed.clone());
        while roots.len() > ANNOUNCED_CAP {
            roots.pop_first();
        }
        Some(parsed)
    }

    /// Tell the person what is addressed to them or signals a sponsored task's
    /// blocker/completion: `watch` clients get a `for_person` line and, with no
    /// client showing notifications itself, the desktop gets one notification
    /// deduplicated across origin and destination threads.
    async fn announce_to_person(&self, event: &Event) {
        let direct = senate_core::attention(event, &self.config.person)
            .or_else(|| self.role_attention(event));
        let is_commission_candidate = event.thread.is_some()
            && ((event.kind == Kind::Answer && !senate_core::is_provisional(event))
                || (event.kind == Kind::Status
                    && StatusPayload::of(event)
                        .is_some_and(|s| s.state == StatusState::Suspended)));
        let root = if let Some(root_seq) = event.thread.filter(|_| is_commission_candidate) {
            self.commission_root_for(&event.committee, root_seq).await
        } else {
            None
        };
        let commission = root.as_ref().and_then(|r| {
            senate_core::commission_signal(event, r, &self.config.person, r.answered)
        });

        let (escalated, text, signal) = if let Some(sig) = commission {
            {
                let mut comm_seen = lock(&self.announced_commissions);
                if !comm_seen.insert((
                    sig.origin_committee.clone(),
                    sig.origin_root,
                    sig.kind,
                    sig.discriminator.clone(),
                )) {
                    return;
                }
                while comm_seen.len() > ANNOUNCED_CAP {
                    comm_seen.pop_first();
                }
            }
            {
                let mut seen = lock(&self.announced_to_person);
                seen.insert((event.committee.clone(), event.seq));
                while seen.len() > ANNOUNCED_CAP {
                    seen.pop_first();
                }
            }
            let escalated = sig.kind == senate_core::CommissionSignalKind::Blocked
                || direct.as_ref().is_some_and(|a| a.escalated);
            let text = if !sig.text.trim().is_empty() {
                sig.text
            } else {
                direct.map(|a| a.text).unwrap_or_default()
            };
            (escalated, text, Some(sig.kind))
        } else if let Some(attention) = direct {
            if event.kind == Kind::Answer && !senate_core::is_provisional(event) {
                if let Some(relayed_id) = event
                    .meta
                    .get(meta::RELAYED_EVENT_ID)
                    .and_then(|v| v.as_str())
                {
                    let mut comm_seen = lock(&self.announced_commissions);
                    if !comm_seen.insert((
                        event.committee.clone(),
                        event.thread.unwrap_or(event.seq),
                        senate_core::CommissionSignalKind::Completed,
                        relayed_id.to_owned(),
                    )) {
                        return;
                    }
                    while comm_seen.len() > ANNOUNCED_CAP {
                        comm_seen.pop_first();
                    }
                } else if let Some(origin) = root.as_ref().and_then(|r| r.origin.as_ref())
                    && let Some(oc) = origin.locator.committee()
                {
                    let mut comm_seen = lock(&self.announced_commissions);
                    comm_seen.insert((
                        oc.clone(),
                        origin.thread,
                        senate_core::CommissionSignalKind::Completed,
                        event.id.to_string(),
                    ));
                    while comm_seen.len() > ANNOUNCED_CAP {
                        comm_seen.pop_first();
                    }
                }
            }
            {
                let mut seen = lock(&self.announced_to_person);
                if !seen.insert((event.committee.clone(), event.seq)) {
                    return;
                }
                while seen.len() > ANNOUNCED_CAP {
                    seen.pop_first();
                }
            }
            (attention.escalated, attention.text, None)
        } else {
            return;
        };
        if let Some(notifications) = &self.notifications {
            // Named as the app names them: aliases as last read, else the
            // short form; never a bracketed id.
            let aliases = lock(&self.display_aliases).as_ref().map(|(_, a)| a.clone());
            let locale = self.locale;
            let line = crate::person::notification_line(
                &event.from,
                event.on_behalf_of.as_ref(),
                &event.kind,
                escalated,
                &text,
                locale,
                |m| crate::person::shown(m, Some(&event.committee), aliases.as_ref(), locale),
            );
            notifications.push(News {
                committee: event.committee.clone(),
                line,
            });
        }
        self.publish(WatchEvent::ForPerson {
            news: Box::new(event.clone()),
            escalated,
            text,
            signal,
        });
        if event.meta.contains_key(meta::CONFERENCE_INVITE)
            || event.meta.contains_key(meta::CONFERENCE_REPORT)
        {
            self.publish(WatchEvent::ConferencesChanged);
        }
    }

    /// Triage verdicts and takeovers off `agent`'s stream (see the module
    /// docs); each agent's stream cancels that agent's own waiting items.
    /// Returns whether the delivery plan may have changed.
    fn observe_task(&self, agent: &SenatorName, event: &Event) -> Result<bool, StoreError> {
        let mut changed = false;
        if event.from == Address::Speaker
            && let Some(triage) = TriagePayload::of(event)
        {
            let root = event.thread.unwrap_or(event.seq);
            self.store
                .record_verdict(&event.committee, root, triage.verdict)?;
            if triage.verdict == TriageVerdict::NeedsHuman {
                let parked =
                    self.store
                        .cancel(Some(agent), &event.committee, root, false, "parked")?;
                if !parked.is_empty() {
                    tracing::info!(
                        %agent,
                        committee = %event.committee,
                        %root,
                        "the Speaker parked this on a person; not pushed"
                    );
                }
            }
            changed = true;
        }
        if let Some(root) = event.thread
            && (answered_for_me_in_takeover(event, agent)
                || answered_for_me_by_a_secretary(event, agent, &self.companion_config.name))
        {
            // The answer a secretary gave in the agent's name is itself
            // pushed to it when it returns: only the question it answers
            // is cancelled then, not the whole thread.
            let whole_thread = !self.answered_in_my_name(agent, event);
            let answered = self.store.cancel(
                Some(agent),
                &event.committee,
                root,
                whole_thread,
                "answered",
            )?;
            if !answered.is_empty() {
                tracing::info!(
                    committee = %event.committee,
                    %root,
                    count = answered.len(),
                    "the Speaker answered this for me while I was away; not pushed (the hand-back note lists it)"
                );
            }
            changed = true;
        }
        if let (Some(root), Some(status)) = (event.thread, StatusPayload::of(event))
            && let Some(who) = &status.takeover
        {
            let cancelled =
                self.store
                    .cancel(Some(agent), &event.committee, root, true, "takeover")?;
            if !cancelled.is_empty() {
                tracing::info!(
                    committee = %event.committee,
                    %root,
                    %who,
                    count = cancelled.len(),
                    "a person took the thread over; its waiting items are cancelled"
                );
            }
            changed = true;
        }
        Ok(changed)
    }

    /// Where `item` goes now, among `cands`, its agent's sessions (see the
    /// module docs).
    fn route<'a>(&self, item: &QueueItem, cands: &[&'a Session]) -> Result<Route<'a>, StoreError> {
        let event = &item.event;
        let target = self.recipient(&item.agent, event, cands)?;
        // A question covered for an away principal is not triaged: the
        // principal's own copy is, when it returns.
        if needs_triage(event, &self.people())
            && self.triaged.load(Ordering::Relaxed)
            && format::cover_principal(event).is_none()
        {
            match self.store.verdict(&event.committee, event.seq)? {
                Some(TriageVerdict::NeedsHuman) => {
                    self.store.cancel(
                        Some(&item.agent),
                        &event.committee,
                        event.seq,
                        false,
                        "parked",
                    )?;
                    return Ok(Route::Nowhere);
                }
                Some(_) => {}
                None => {
                    let waited = (chrono::Utc::now() - item.enqueued_at)
                        .to_std()
                        .unwrap_or_default();
                    if waited < self.timing.triage_wait {
                        return Ok(Route::Wait {
                            until: Instant::now() + (self.timing.triage_wait - waited),
                            to: target,
                        });
                    }
                }
            }
        }
        Ok(target.map_or(Route::Nowhere, Route::To))
    }

    /// The session of `agent` that `event` goes to: its thread's owner
    /// while that is a live session of this agent, else the usual choice
    /// ([`routing::choose`]).
    fn recipient<'a>(
        &self,
        agent: &SenatorName,
        event: &Event,
        cands: &[&'a Session],
    ) -> Result<Option<&'a Session>, StoreError> {
        if let Some(root) = event.thread
            && let Some(owner) = self.store.owner(&event.committee, root)?
            && &owner.agent == agent
            && let Some(session) = cands.iter().find(|s| s.session_id == owner.session)
        {
            return Ok(Some(session));
        }
        Ok(routing::choose(event, cands, routing::cwd_contains))
    }

    /// The event as pushed to `agent`: for reassigned work it says whose
    /// message it was; a root that went through triage carries the verdict
    /// in `meta.triage`, so its header can say so (`unsure` when none came
    /// in time).
    fn annotate(&self, agent: &SenatorName, mut event: Event) -> Event {
        event.meta.remove(format::COVERING_META);
        event.meta.remove(format::SPEAKER_META);
        event.meta.remove(format::CHAIR_META);
        // The daemon's own mark on a question queued for a secretary to
        // cover stands; on anything addressed to the agent itself it is
        // not ours.
        if event.is_directed_to(&Address::senator(agent)) {
            event.meta.remove(format::COVER_META);
        }
        event.meta.remove(format::COVER_NOTES_META);
        if !event.is_directed_to(&Address::senator(agent)) && self.for_chair(agent, &event) {
            event.meta.insert(
                format::CHAIR_META.into(),
                event.committee.to_string().into(),
            );
        }
        if !event.is_directed_to(&Address::senator(agent)) && self.for_speaker(agent, &event) {
            let senate = self
                .senate_path()
                .map(|p| p.to_string())
                .unwrap_or_default();
            event
                .meta
                .insert(format::SPEAKER_META.into(), senate.into());
        }
        if !event.is_directed_to(&Address::senator(agent))
            && let Some(old) = lock(&self.covering).covered_for(&event, agent)
        {
            event
                .meta
                .insert(format::COVERING_META.into(), old.to_string().into());
        }
        // Where nothing triages, no verdict is not "the Speaker was too slow".
        if needs_triage(&event, &self.people())
            && self.triaged.load(Ordering::Relaxed)
            && format::cover_principal(&event).is_none()
        {
            let verdict = self
                .store
                .verdict(&event.committee, event.seq)
                .ok()
                .flatten();
            let triage = TriagePayload {
                verdict: verdict.unwrap_or(TriageVerdict::Unsure),
                p_needs_human: 0.0,
                p_agent: 0.0,
                p_unsure: 0.0,
                rule: None,
                reason: verdict
                    .is_none()
                    .then(|| "the Speaker gave no verdict in time".into()),
            };
            event.meta.insert(meta::TRIAGE.into(), triage.value());
        }
        event
    }

    /// The session, as `agent`, now owns the threads of the roots it was
    /// pushed.
    fn own_roots(
        &self,
        agent: &SenatorName,
        events: &[Event],
        sid: &str,
    ) -> Result<(), StoreError> {
        let owner = TaskOwner {
            agent: agent.clone(),
            session: sid.to_string(),
        };
        for e in events.iter().filter(|e| e.thread.is_none()) {
            self.store.set_owner(&e.committee, e.seq, &owner)?;
        }
        Ok(())
    }

    /// The pending cap for an item of `agent` on `committee` taken in now:
    /// [`PENDING_CAP`] with no live session of the agent bound there, none
    /// otherwise. The store applies it in the intake's own transaction.
    pub(crate) fn unbound_cap(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
    ) -> Result<Option<usize>, StoreError> {
        let bound = self
            .store
            .live_sessions()?
            .iter()
            .any(|s| &s.agent == agent && s.committee() == Some(committee));
        Ok((!bound).then_some(PENDING_CAP))
    }

    /// Log what the cap dropped at an intake.
    pub(crate) fn note_capped(&self, agent: &SenatorName, committee: &CommitteeId, dropped: usize) {
        if dropped > 0 {
            tracing::warn!(
                %agent,
                %committee,
                dropped,
                "no session is bound; dropped the oldest waiting items (keeping {PENDING_CAP}); \
                 the next push says so"
            );
        }
    }

    /// `PUT` `agent`'s `delivered` cursor on `committee` when it moved.
    pub(crate) async fn report_cursor(&self, agent: &SenatorName, committee: &CommitteeId) {
        let row = match self.store.cursor(agent, committee) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(%agent, %committee, "reading cursor: {e}");
                return;
            }
        };
        if row.delivered <= row.reported {
            return;
        }
        match self
            .api
            .put_cursor(committee, api::CURSOR_DELIVERED, Some(agent), row.delivered)
            .await
        {
            Ok(_) => {
                if let Err(e) = self.store.mark_reported(agent, committee, row.delivered) {
                    tracing::warn!(%agent, %committee, "recording cursor report: {e}");
                }
            }
            Err(e) => tracing::debug!(%agent, %committee, "cursor report failed: {e}"),
        }
    }

    /// `agent`'s heartbeat on `committee`: its own live sessions there and
    /// its own delivered cursor.
    pub(crate) async fn heartbeat(&self, agent: &SenatorName, committee: &CommitteeId) {
        // Its own sessions only. Every stream of every agent beats once a
        // minute, and each beat used to check every live session of every
        // agent to count its own: streams times sessions. The sweep still
        // checks them all.
        let (sessions, cursor) = match (
            self.checked_live_sessions_of(Some(agent)),
            self.store.delivered_cursor(agent, committee),
        ) {
            (Ok(s), Ok(c)) => (
                s.iter()
                    .filter(|s| &s.agent == agent && s.committee() == Some(committee))
                    .count(),
                c,
            ),
            (Err(e), _) | (_, Err(e)) => {
                tracing::warn!(%agent, %committee, "reading state for heartbeat: {e}");
                return;
            }
        };
        let beat = Heartbeat {
            paused: false,
            agent: agent.clone(),
            sessions: u32::try_from(sessions).unwrap_or(u32::MAX),
            cursor,
            left: false,
        };
        if let Err(e) = self.api.heartbeat(committee, &beat).await {
            tracing::debug!(%agent, %committee, "heartbeat failed: {e}");
        }
    }

    /// Tell the server `agent` left `committee` here: no session of it is
    /// bound there any more, so it is away from now on.
    pub(crate) async fn leave(&self, agent: &SenatorName, committee: &CommitteeId) {
        let cursor = match self.store.delivered_cursor(agent, committee) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(%agent, %committee, "reading the cursor to leave: {e}");
                return;
            }
        };
        // A paused seat is away on purpose: absent and paused at once.
        let paused = self
            .store
            .paused(agent)
            .ok()
            .flatten()
            .is_some_and(|p| &p.committee == committee);
        let beat = Heartbeat {
            paused,
            agent: agent.clone(),
            sessions: 0,
            cursor,
            left: true,
        };
        match self.api.heartbeat(committee, &beat).await {
            Ok(()) => tracing::info!(%agent, %committee, "told the server the agent left"),
            Err(e) => tracing::debug!(%agent, %committee, "telling the server the agent left: {e}"),
        }
    }

    // ---- delivery --------------------------------------------------------

    /// Whether `sid`'s inbox may be pushed to now. `held`: items are held
    /// for the session after an inbox failure.
    fn hold(&self, sid: &str, held: bool, now: Instant) -> Hold {
        let pushes = lock(&self.pushes);
        let Some(p) = pushes.get(sid) else {
            return Hold::Ready;
        };
        if held && p.failures > INBOX_RETRIES {
            return Hold::Indefinitely;
        }
        let mut at = now;
        if held && let Some(retry) = p.retry_at {
            at = at.max(retry);
        }
        if let Some(last) = p.last_attempt {
            at = at.max(last + self.timing.push_spacing);
        }
        if at > now {
            Hold::Until(at)
        } else {
            Hold::Ready
        }
    }

    fn note_attempt(&self, sid: &str) {
        lock(&self.pushes)
            .entry(sid.to_string())
            .or_default()
            .last_attempt = Some(Instant::now());
    }

    fn note_delivered(&self, sid: &str) {
        if let Some(p) = lock(&self.pushes).get_mut(sid) {
            p.failures = 0;
            p.retry_at = None;
        }
    }

    /// The inbox did not take a batch; when to retry, if retries remain.
    fn note_refused(&self, sid: &str) -> Option<Duration> {
        let mut pushes = lock(&self.pushes);
        let p = pushes.entry(sid.to_string()).or_default();
        p.failures = p.failures.saturating_add(1);
        if p.failures > INBOX_RETRIES {
            p.retry_at = None;
            return None;
        }
        let delay = retry_delay(&self.timing, p.failures);
        p.retry_at = Some(Instant::now() + delay);
        Some(delay)
    }

    /// One pass: route pending items, add items held for sessions with an
    /// inbox, and push each session's share. Returns when a held session
    /// becomes ready, if one is waiting.
    async fn delivery_pass(self: &Arc<Self>) -> anyhow::Result<Option<Instant>> {
        let cover_due = self.cover_pass().await;
        self.chair_pass().await;
        let pending = self.store.pending()?;
        let sessions = self.checked_live_sessions()?;
        let mut plan: BTreeMap<String, Vec<QueueItem>> = BTreeMap::new();
        let mut due: Option<Instant> = cover_due;
        let mut waiting: BTreeSet<String> = BTreeSet::new();
        let mut for_companion: Option<QueueItem> = None;
        for item in pending {
            let cands = routing::candidates(&sessions, &item.agent, &item.event.committee);
            let route = self.route(&item, &cands)?;
            if !matches!(route, Route::Wait { .. })
                && for_companion.is_none()
                && self.companion_wanted(&item, &cands)
            {
                for_companion = Some(item);
                continue;
            }
            match route {
                Route::To(s) => plan.entry(s.session_id.clone()).or_default().push(item),
                Route::Wait { until, to } => {
                    self.observe_route(
                        &item.event.committee,
                        item.event.seq,
                        Some(&item.agent),
                        senate_observe_protocol::RoutePhase::Queued,
                        Some(senate_observe_protocol::HoldReason::AwaitingTriage),
                    );
                    due = Some(due.map_or(until, |d| d.min(until)));
                    if let Some(s) = to {
                        waiting.insert(s.session_id.clone());
                    }
                }
                Route::Nowhere => {
                    if self
                        .observe
                        .as_ref()
                        .is_some_and(|registry| registry.is_watched())
                    {
                        let paused = self
                            .store
                            .paused(&item.agent)
                            .ok()
                            .flatten()
                            .is_some_and(|pause| pause.committee == item.event.committee);
                        let reason = if paused {
                            senate_observe_protocol::HoldReason::Paused
                        } else {
                            senate_observe_protocol::HoldReason::Offline
                        };
                        self.observe_route(
                            &item.event.committee,
                            item.event.seq,
                            Some(&item.agent),
                            senate_observe_protocol::RoutePhase::Queued,
                            Some(reason),
                        );
                    }
                }
            }
        }
        if let Some(item) = for_companion {
            self.spawn_companion(item)?;
        }
        // A session with an item waiting on triage gets nothing yet: its push
        // waits so it stays one message in seq order.
        plan.retain(|sid, _| !waiting.contains(sid));
        // Items held after an inbox failure go back to that inbox, ahead of
        // anything newer.
        for s in sessions.iter().filter(|s| self.ladder.can_push(s)) {
            let held = self.store.queued_for(&s.session_id)?;
            if !held.is_empty() {
                plan.entry(s.session_id.clone()).or_default().extend(held);
            }
        }
        let now = Instant::now();
        let mut again = false;
        for (sid, mut items) in plan {
            let Some(session) = sessions.iter().find(|s| s.session_id == sid) else {
                continue;
            };
            if self.ladder.can_push(session) {
                let held = items.iter().any(|i| i.status == ItemStatus::Queued);
                match self.hold(&sid, held, now) {
                    Hold::Ready => {}
                    Hold::Until(at) => {
                        if self
                            .observe
                            .as_ref()
                            .is_some_and(|registry| registry.is_watched())
                        {
                            for item in &items {
                                self.observe_route(
                                    &item.event.committee,
                                    item.event.seq,
                                    Some(&item.agent),
                                    senate_observe_protocol::RoutePhase::Queued,
                                    Some(senate_observe_protocol::HoldReason::Busy),
                                );
                            }
                        }
                        due = Some(due.map_or(at, |d| d.min(at)));
                        continue;
                    }
                    Hold::Indefinitely => continue,
                }
            }
            items.sort_by_key(QueueItem::key);
            again |= self.deliver_to(session, items).await?;
        }
        if again {
            self.work.notify_one();
        }
        if let Some(at) = self.check_deliveries(&sessions).await {
            due = Some(due.map_or(at, |d| d.min(at)));
        }
        Ok(due)
    }

    /// A Claude process inbox can stay up while its visible context is unbound.
    /// Call under the binding read lock so a new refusal cannot race a push.
    fn can_push(&self, session: &Session) -> Result<bool, StoreError> {
        let unbound = session.runtime == Runtime::Claude
            && self
                .store
                .session_host(&session.session_id)?
                .is_some_and(|id| {
                    crate::host::unbound_context(&Paths::new(&self.home), &id).is_some()
                });
        Ok(!unbound && self.ladder.can_push(session))
    }

    /// Push one session's items as one message. Every item routed to a
    /// session is its agent's. Returns whether another pass is needed
    /// (items held back, or the session turned out gone).
    async fn deliver_to(&self, session: &Session, items: Vec<QueueItem>) -> anyhow::Result<bool> {
        let _binding = self.session_bindings.read().await;
        let sid = session.session_id.as_str();
        let agent = &session.agent;
        if session.runtime == Runtime::Codex
            && lock(&self.active_stop_notices)
                .values()
                .any(|stopping| stopping == agent)
        {
            // Keep pending work queued until the stop finishes or is refused.
            return Ok(false);
        }
        // The routing pass may have selected this session before a join committed.
        if !self.store.session(sid)?.is_some_and(|s| {
            s.is_live()
                && s.incarnation == session.incarnation
                && s.agent == *agent
                && s.committee() == session.committee()
        }) {
            return Ok(true);
        }
        let keys: Vec<ItemKey> = items
            .iter()
            .filter(|i| &i.agent == agent)
            .map(QueueItem::key)
            .collect();
        if !self.can_push(session)? {
            // Nothing can be pushed to it, so what is routed to it waits for
            // its next hook. Hold it straight from pending: were it in
            // flight first, a hook running just then would find nothing and
            // the backlog would wait for the hook after it.
            let held = self
                .store
                .hold_pending_for_hooks(&keys, sid, session.incarnation)?;
            self.observe_routes(
                &held,
                senate_observe_protocol::RoutePhase::HeldForHook,
                Some(senate_observe_protocol::HoldReason::NoPush),
            );
            if !held.is_empty() {
                tracing::info!(
                    session = sid,
                    count = held.len(),
                    "held for the session's next hook"
                );
            }
            return Ok(false);
        }
        let claimed = self
            .store
            .claim_inflight_with_held(&keys, sid, session.incarnation)?;
        if self
            .observe
            .as_ref()
            .is_some_and(|registry| registry.is_watched())
        {
            for item in items
                .iter()
                .filter(|item| item.status == ItemStatus::Queued && claimed.contains(&item.key()))
            {
                self.observe_route(
                    &item.event.committee,
                    item.event.seq,
                    Some(agent),
                    senate_observe_protocol::RoutePhase::Released,
                    None,
                );
            }
        }
        let resent: Vec<ItemKey> = items
            .iter()
            .filter(|i| i.redelivered && claimed.contains(&i.key()))
            .map(QueueItem::key)
            .collect();
        let mut events: Vec<Event> = items
            .into_iter()
            .filter(|i| claimed.contains(&i.key()))
            .map(|i| self.annotate(agent, i.event))
            .collect();
        events.sort_by(|a, b| (&a.committee, a.seq).cmp(&(&b.committee, b.seq)));
        self.with_cover_notes(&mut events).await;
        let Some(committee) = events.first().map(|e| e.committee.clone()) else {
            return Ok(false);
        };
        let dropped = self.store.dropped(agent, &committee)?;
        let take = events.len().min(MAX_BATCH_EVENTS);
        // Said of the whole batch offered; an item it holds back to a later
        // push keeps its flag and the note comes again with it.
        let notes = format::PushNotes {
            dropped,
            redelivered: keys_of(agent, &events[..take])
                .iter()
                .any(|k| resent.contains(k)),
        };
        self.refresh_display_aliases().await;
        let rendered = format::render_push_noting(
            &events[..take],
            &self.reader(agent),
            INBOX_MAX_CHARS,
            events.len() - take,
            notes,
            self.locale,
        );
        let later = keys_of(agent, &events[rendered.included..]);
        events.truncate(rendered.included);
        let mut again = false;
        if !later.is_empty() {
            self.store.release(&later, sid, session.incarnation)?;
            again = true;
        }
        let now = keys_of(agent, &events);
        let batch = Batch {
            committee: Some(committee.clone()),
            events,
            text: rendered.text,
        };
        self.watch_claude_handoff(session).await;
        self.note_attempt(sid);
        let report = self.ladder.deliver(session, &batch).await;
        tracing::debug!(session = sid, attempts = ?report.attempts, "delivery ladder");
        match report.outcome {
            DeliveryOutcome::Injected => {
                let via = match report.attempts.last().map(|(name, _)| *name) {
                    Some("claude-inbox") => "inbox",
                    Some("codex-app-server") => "codex",
                    Some(name) => name,
                    None => "push",
                };
                let delivered = self
                    .store
                    .finish_inflight(&now, sid, session.incarnation, via)?;
                if delivered.is_empty() {
                    return Ok(true);
                }
                self.observe_routes(
                    &delivered,
                    senate_observe_protocol::RoutePhase::Delivered,
                    None,
                );
                self.own_roots(agent, &batch.events, sid)?;
                self.store.record_transport(session, true)?;
                self.store.consume_dropped(agent, &committee, dropped)?;
                self.note_delivered(sid);
                tracing::info!(
                    session = sid,
                    %agent,
                    count = now.len(),
                    via,
                    "pushed into the session"
                );
            }
            DeliveryOutcome::Spawned => {
                if self
                    .store
                    .finish_inflight(&now, sid, session.incarnation, "spawned")?
                    .is_empty()
                {
                    return Ok(true);
                }
                self.own_roots(agent, &batch.events, sid)?;
                self.store.consume_dropped(agent, &committee, dropped)?;
            }
            DeliveryOutcome::Queued => {
                let held = self.store.hold_for_hooks(&now, sid, session.incarnation)?;
                if held.is_empty() {
                    return Ok(false);
                }
                self.observe_routes(
                    &held,
                    senate_observe_protocol::RoutePhase::HeldForHook,
                    Some(senate_observe_protocol::HoldReason::Retry),
                );
                if let Some(delay) = self.note_refused(sid) {
                    // Recompute the delivery loop's timer with the retry
                    // just scheduled, even with no future hook or event.
                    again = true;
                    let why = report
                        .attempts
                        .iter()
                        .find_map(|(_, o)| match o {
                            DeliveryOutcome::Unavailable { reason, .. }
                                if !reason.starts_with("not a ")
                                    && !reason.starts_with("not an ") =>
                            {
                                Some(reason.as_str())
                            }
                            _ => None,
                        })
                        .unwrap_or("");
                    tracing::info!(
                        session = sid,
                        count = now.len(),
                        why,
                        "the push was not taken; held for the session's next hook and retried in \
                         {delay:?}"
                    );
                } else {
                    tracing::warn!(
                        session = sid,
                        count = now.len(),
                        "the inbox did not take the batch after {INBOX_RETRIES} retries; it waits \
                         for the session's next hook"
                    );
                }
            }
            DeliveryOutcome::Unavailable {
                reason,
                unreachable,
            } => {
                if self
                    .store
                    .release(&now, sid, session.incarnation)?
                    .is_empty()
                {
                    return Ok(true);
                }
                if unreachable {
                    tracing::warn!(session = sid, %reason, "session unreachable; marking stale");
                    if !self.store.record_transport(session, false)? {
                        return Ok(true);
                    }
                    self.no_longer_working(sid);
                    lock(&self.pushes).remove(sid);
                    self.committees_changed.notify_one();
                    again = true;
                } else {
                    tracing::warn!(session = sid, %reason, "no delivery adapter took the batch");
                }
            }
        }
        Ok(again)
    }

    // ---- the desktop app: approvals and watch -------------------------------

    fn dedicated_codex_route(
        &self,
        session: &str,
    ) -> Result<Option<crate::delivery::codex::Transport>, StoreError> {
        let paths = Paths::new(&self.home);
        Ok(self.store.codex_backend(session)?.map(|host| {
            crate::delivery::codex::Transport::Unix(crate::host::codex_backend::socket(
                &paths, &host,
            ))
        }))
    }

    /// One approvals subscriber per live Codex session.
    pub(crate) fn reconcile_approvals(&self) {
        match self.checked_live_sessions() {
            Ok(sessions) => {
                let codex: Vec<String> = sessions
                    .into_iter()
                    .filter(|s| s.runtime == Runtime::Codex)
                    .map(|s| s.session_id)
                    .collect();
                // One relay watches the Codex sessions of every Senate.
                let all: Vec<String> = {
                    let mut by_senate = lock(&self.codex_sessions);
                    by_senate.insert(self.index, codex);
                    by_senate.values().flatten().cloned().collect()
                };
                let all: Vec<_> = all
                    .into_iter()
                    .filter_map(|session| match self.dedicated_codex_route(&session) {
                        Ok(route) => {
                            self.codex_routes.set(&session, route);
                            Some(session)
                        }
                        Err(error) => {
                            tracing::warn!(%error, session, "could not resolve Codex backend");
                            None
                        }
                    })
                    .collect();
                self.codex_routes.retain(&all);
                self.relay.reconcile(&all);
            }
            Err(e) => tracing::warn!("reading sessions for the approvals relay: {e}"),
        }
    }

    async fn answer_desktop_approval(
        &self,
        id: &str,
        decision: crate::approvals::Decision,
        expected: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<crate::approvals::Approval, IpcError> {
        let approval = self.relay
            .answer_with(id, decision, None, |approval| {
                if expected.is_some_and(|expected| approval.received_at != expected) {
                    return Err("The permission prompt changed while awaiting confirmation".into());
                }
                if self
                    .store
                    .session_host(&approval.session_id)
                    .map_err(|e| e.to_string())?
                    .is_some()
                    || self.hosts.unpublished(&approval.session_id)
                {
                    let message = self.locale.pick(
                        "请使用 senate session approve（应用中会话的允许/拒绝按钮），或 senate attach 在托管会话的终端内处理此权限请求。",
                        "Use senate session approve (the session's Allow and Deny buttons in the app), or senate attach to handle this approval in the hosted session's terminal.",
                    );
                    return Err(message.into());
                }
                Ok(())
            })
            .await
            .map_err(IpcError::bad_request)?;
        if self
            .observe
            .as_ref()
            .is_some_and(|registry| registry.is_watched())
            && let Ok(Some(session)) = self.store.session(&approval.session_id)
        {
            self.observe_approval_decided(
                &approval.id,
                &session,
                observe::approval_tool(approval.kind),
                decision,
            );
        }
        Ok(approval)
    }

    fn publish(&self, event: WatchEvent) {
        // Nobody watching is not an error.
        let _ = self.watch.send(event);
    }

    /// After a request that may start or end a host: tell watchers when
    /// it went through.
    fn sessions_changed(&self, reply: Reply) -> Reply {
        if reply.ok {
            self.publish(WatchEvent::Sessions);
        }
        reply
    }

    fn publish_status(&self) {
        if self.watch.receiver_count() == 0 {
            return;
        }
        match self.on_status() {
            Ok(status) => self.publish(WatchEvent::Status(Box::new(status))),
            Err(e) => tracing::debug!("status for watchers: {e}"),
        }
    }

    // ---- the companion session ---------------------------------------------

    /// Whether `item` should go to a companion now (see the module docs):
    /// companions are on and none is running, it is a root question to its
    /// agent not tried yet, and no session of that agent has been active
    /// within `idle_secs`.
    fn companion_wanted(&self, item: &QueueItem, cands: &[&Session]) -> bool {
        let event = &item.event;
        let config = &self.companion_config;
        if !config.enabled
            || event.is_chair_discussion()
            || event.kind != Kind::Question
            || event.thread.is_some()
            || !event.is_directed_to(&Address::senator(&item.agent))
            || lock(&self.companion).is_some()
            || lock(&self.companion_tried).contains(&item.key())
        {
            return false;
        }
        let idle = chrono::Duration::from_std(config.idle()).unwrap_or(chrono::Duration::MAX);
        let now = chrono::Utc::now();
        cands.iter().all(|s| now - s.last_seen > idle)
    }

    /// Start a companion for `item`: a fork of its agent's latest Claude
    /// Code session on its committee. The item is in flight for it until it
    /// exits. A question for an agent with no Claude Code session on record
    /// (a Codex agent) waits: only Claude Code sessions can be forked.
    fn spawn_companion(self: &Arc<Self>, item: QueueItem) -> Result<(), StoreError> {
        let key = item.key();
        lock(&self.companion_tried).insert(key.clone());
        let committee = item.event.committee.clone();
        let agent = item.agent.clone();
        let base = self.store.current_sessions()?.into_iter().find(|s| {
            s.committee() == Some(&committee)
                && s.agent == agent
                && s.runtime == Runtime::Claude
                && s.transcript_path.is_some()
                && !s.session_id.starts_with(companion::SESSION_PREFIX)
        });
        let Some(base) = base else {
            tracing::info!(
                %agent,
                %committee,
                seq = %item.event.seq,
                "no earlier Claude Code session of this agent on the committee to fork; the \
                 question waits"
            );
            return Ok(());
        };
        let sid = format!("{}{}", companion::SESSION_PREFIX, EventId::new());
        let keys = vec![key];
        if self.store.claim_inflight(&keys, &sid, 1)?.is_empty() {
            return Ok(());
        }
        let notes = format::PushNotes {
            redelivered: item.redelivered,
            ..format::PushNotes::default()
        };
        let event = self.annotate(&agent, item.event);
        let pushed = format::render_push_noting(
            std::slice::from_ref(&event),
            &self.reader(&agent),
            INBOX_MAX_CHARS,
            0,
            notes,
            self.locale,
        );
        let prompt = companion::prompt(&agent, &event, &pushed.text, self.locale);
        *lock(&self.companion) = Some(companion::Running {
            session_id: sid.clone(),
            owner: None,
            agent: agent.clone(),
            committee: committee.clone(),
            root: event.seq,
            cwd: base.cwd.clone(),
            branch: base.branch.clone(),
            git_root: base.git_root.clone(),
            answered: false,
        });
        tracing::info!(
            %committee,
            seq = %event.seq,
            resume = %base.session_id,
            companion = %sid,
            outcome = ?DeliveryOutcome::Spawned,
            "a companion session takes the question"
        );
        let shared = self.clone();
        tokio::spawn(async move {
            let mut command = tokio::process::Command::new(&shared.companion_config.claude_bin);
            command.env(crate::paths::HOME_ENV, &shared.home);
            shared.config.remove_webhook_secrets(&mut command);
            let outcome = companion::run(
                &shared.companion_config,
                &base.session_id,
                &base.cwd,
                &sid,
                command,
                &prompt,
                |pid| {
                    if let Some(running) = lock(&shared.companion)
                        .as_mut()
                        .filter(|running| running.session_id == sid)
                    {
                        running.owner = kernel_process::inspect(pid)
                            .and_then(|process| {
                                kernel_process::BoundProcess::capture(process.identity)
                            })
                            .ok();
                    }
                },
            )
            .await;
            let answered = lock(&shared.companion)
                .take()
                .is_some_and(|running| running.answered);
            let settled = if answered {
                shared.store.finish_inflight(&keys, &sid, 1, "companion")
            } else {
                shared.store.release(&keys, &sid, 1)
            };
            if let Err(e) = settled {
                tracing::warn!(companion = %sid, "recording the companion's outcome: {e}");
            }
            if answered {
                tracing::info!(companion = %sid, ?outcome, "the companion answered");
            } else {
                tracing::warn!(
                    companion = %sid,
                    ?outcome,
                    "the companion did not answer; the question waits for a session"
                );
            }
            shared.work.notify_one();
        });
        Ok(())
    }

    /// The running companion as a session, if `selector` names it.
    fn companion_session(&self, selector: &SessionSelector) -> Option<Session> {
        let sid = selector.session_id.as_deref()?;
        let running = lock(&self.companion);
        let c = running.as_ref().filter(|c| c.session_id == sid)?;
        let now = chrono::Utc::now();
        Some(Session {
            incarnation: 1,
            session_id: c.session_id.clone(),
            runtime: Runtime::Claude,
            agent: c.agent.clone(),
            agent_source: agent::AgentSource::Harness,
            cwd: c.cwd.clone(),
            git_root: c.git_root.clone(),
            branch: c.branch.clone(),
            inferred_committee: None,
            committee_source: None,
            joined_committee: Some(c.committee.clone()),
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            state: SessionState::Live,
            started_at: now,
            last_seen: now,
            socket_ok: None,
        })
    }

    fn is_companion(session: &Session) -> bool {
        session.session_id.starts_with(companion::SESSION_PREFIX)
    }

    /// A companion may answer and read, nothing else.
    fn companion_refusal(&self, request: &Request) -> Option<IpcError> {
        let (op, session) = match request {
            Request::Ask { session, .. } => ("ask", session),
            Request::Join { session, .. } | Request::JoinAs { session, .. } => ("join", session),
            Request::Post { session, .. } => ("post", session),
            Request::Duty { session, .. } => ("duty", session),
            Request::Task { session, .. } => ("status", session),
            Request::Escalate { session, .. } => ("escalate", session),
            Request::Take { session, .. } => ("take", session),
            Request::Inbox { session, .. } => ("inbox", session),
            Request::Checkpoint { session, .. } => ("checkpoint", session),
            Request::Send { session, .. } => ("send", session),
            Request::Secretaries { session, .. } => ("secretaries", session),
            Request::SecretaryWork { session, .. } => ("secretary_work", session),
            Request::SetChair { session, .. } => ("set_chair", session),
            Request::ChairDocket { session } => ("chair_docket", session),
            Request::JointPropose { session, .. } => ("joint_propose", session),
            Request::ChairRoute { session, .. } => ("chair_route", session),
            Request::ChairCover { session, .. } => ("chair_cover", session),
            Request::SecretaryCover { session, .. } => ("secretary_cover", session),
            Request::ChairEscalate { session, .. } => ("chair_escalate", session),
            Request::Spawn { session, .. } => ("spawn", session),
            Request::DeskOpenCommittee { session, .. } => ("open_committee", session),
            Request::Restore { session, .. } => ("restore", session),
            Request::Stop { session, .. } => ("stop", session),
            Request::Terminal { session, .. } => ("terminal", session),
            _ => return None,
        };
        self.companion_session(session).map(|_| {
            IpcError::bad_request(format!(
                "a companion session only answers its question and reads; `{op}` is not for it"
            ))
        })
    }

    // ---- IPC handlers ----------------------------------------------------

    async fn dispatch(self: &Arc<Self>, request: Request) -> Reply {
        if let Some(refused) = self.companion_refusal(&request) {
            return Reply::err(refused);
        }
        match request {
            Request::SetSecretarySession {
                target_session,
                senator,
                principal,
                appointed,
            } => wrap(
                on_heap(|| self.on_set_secretary_session(target_session, senator, principal, appointed)).await,
            ),
            Request::Desk { set } => wrap(on_heap(|| self.on_desk(set)).await),
            Request::SecretaryWork {
                session,
                principal,
                operation,
            } => wrap(on_heap(|| self.on_secretary_work(&session, principal, operation)).await),
            Request::Ping => Reply::ok(&Pong {
                protocol: ipc::PROTOCOL_VERSION,
                pid: std::process::id(),
                person: self.config.person.clone(),
                locale: self.locale,
                version: env!("CARGO_PKG_VERSION").to_string(),
            }),
            Request::Aliases => {
                let result = self.api.aliases().await.map_err(server_error);
                if let Ok(aliases) = &result {
                    *lock(&self.display_aliases) = Some((Instant::now(), aliases.clone()));
                }
                wrap(result)
            }
            Request::OpenCommittee { committee } => wrap(on_heap(|| self.on_open_committee(committee)).await),
            Request::DeskOpenCommittee {
                session,
                committee,
                cwd,
                runtime,
                profile,
                alias,
                prompt,
            } => self.sessions_changed(wrap(
                on_heap(|| self.on_desk_open_committee(
                    &session,
                    committee,
                    desk_open::ChairOrder {
                        cwd,
                        runtime,
                        profile,
                        alias,
                        prompt,
                    },
                )).await,
            )),
            Request::ArchiveCommittee {
                committee,
                archived,
                id,
            } => wrap(on_heap(|| self.on_archive_committee(committee, archived, id)).await),
            Request::JointOpen { mandate } => wrap(on_heap(|| self.api.open_joint(&mandate)).await.map_err(server_error)),
            Request::JointDissolve { name } => wrap(on_heap(|| self.api.dissolve_joint(&name)).await.map_err(server_error)),
            Request::JointList { session } => wrap(on_heap(|| self.joint_list(&session)).await),
            Request::JointPropose { session, mandate, reason } => wrap(on_heap(|| self.joint_propose(&session, mandate,reason)).await),
            Request::ArchivedCommittees => wrap(
                self.api
                    .me()
                    .await
                    .map(|me| me.archived)
                    .map_err(server_error),
            ),
            Request::FindSession { senator } => wrap(on_heap(|| self.on_find_session(senator)).await),
            Request::Terminal { session, action } => {
                wrap(on_heap(|| self.on_terminal(&session, action)).await)
            }
            Request::DefaultSecretary => wrap(on_heap(|| self.on_default_secretary()).await),
            Request::EnsureSecretary => {
                self.sessions_changed(wrap(on_heap(|| self.on_ensure_secretary()).await))
            }
            Request::Roster => wrap(on_heap(|| self.on_roster()).await),
            Request::SetAlias { senator, alias, committee } => {
                wrap(on_heap(|| self.on_set_alias(senator, alias, committee)).await)
            }
            Request::RemoveAlias {
                primary,
                alias,
                committee,
            } => wrap(
                self.api
                    .remove_alias(&primary, &alias, committee.as_ref())
                    .await
                    .map(|()| serde_json::json!({}))
                    .map_err(|error| match error.status() {
                        // No such route: a server from before aliases could be removed.
                        Some(404 | 405) => IpcError::bad_request(self.locale.pick(
                            "这个 Senate 的服务器版本太旧，不支持 senator unalias；请先升级它。",
                            "This Senate's server is too old for senator unalias; upgrade it first.",
                        )),
                        _ => server_error(error),
                    }),
            ),
            Request::Spawn {
                attempt_id,
                session,
                runtime,
                profile,
                committee,
                alias,
                duty,
                cwd,
                chair,
                secretary,
                prompt,
                model,
            } => {
                if secretary && session != SessionSelector::default() {
                    return Reply::err(IpcError::new(codes::NOT_A_PERSON, self.locale.pick(
                        "只有人员可以任命办公桌秘书。", "Only a person may appoint a desk secretary.")));
                }
                let input = host_policy::SpawnInput {
                    runtime,
                    profile,
                    committee,
                    alias,
                    duty,
                    cwd,
                    chair,
                    secretary,
                    prompt,
                    model,
                };
                let result = match attempt_id {
                    Some(id) => on_heap(|| self.on_spawn_attempt(&session, input, &id)).await,
                    None => match self.resolve_spawn_order(input) {
                        Ok(order) => on_heap(|| self.on_hosted_spawn(&session, order)).await,
                        Err(error) => return Reply::err(error),
                    },
                };
                self.sessions_changed(wrap(result))
            }
            Request::RebindHost { host, to } => wrap(on_heap(|| self.repair_agy_binding(&host, &to)).await),
            Request::Restore {
                session,
                senator,
                model,
            } => self.sessions_changed(wrap(on_heap(|| self.on_hosted_restore(&session, &senator, model)).await)),
            Request::Stop {
                session,
                senator,
                cleanup_worktree,
                force,
            } => self.sessions_changed(wrap(on_heap(|| self.on_hosted_stop(&session, &senator, force, cleanup_worktree)).await)),
            Request::Pause {
                senator,
                force,
                timeout_secs,
            } => self.sessions_changed(wrap(on_heap(|| self.on_pause(&senator, force, timeout_secs)).await)),
            Request::RestartHost { senator, host, force } => {
                self.sessions_changed(wrap(on_heap(|| self.on_restart_host(&senator, &host, force)).await))
            }
            Request::Resume { senator } => {
                self.sessions_changed(wrap(on_heap(|| self.on_resume(&senator)).await))
            }
            Request::Replace {
                senator,
                prompt,
                model,
            } => self.sessions_changed(wrap(on_heap(|| self.on_replace(&senator, prompt, model)).await)),
            Request::AttachInfo { target } => wrap(on_heap(|| self.on_attach_info(target)).await),
            Request::AttachChoices => {
                self.refresh_display_aliases().await;
                let aliases = lock(&self.display_aliases).as_ref().map(|(_, a)| a.clone());
                wrap(on_heap(|| self.session_rows(false, aliases)).await)
            }
            Request::ResolveSessionRole { role } => wrap(on_heap(|| self.resolve_session_role(role)).await),
            Request::SessionRoleNames => wrap(self.session_role_names()),
            Request::Attach { senator } => wrap(on_heap(|| self.on_attach(senator)).await),
            Request::Receipt { committee, seq } => wrap(on_heap(|| self.receipt(&committee, seq)).await),
            Request::SetCommitteeSeat { committee, request } => {
                wrap(self.set_committee_seat(&committee, &request).await)
            }
            Request::Schedule { command } => wrap(self.api.schedule(&command, self.config.locale).await.map_err(server_error)),
            Request::DeskWorker { command } => wrap(self.api.desk_worker(&command).await.map_err(server_error)),
            Request::ServerHealth => match self.api.me().await {
                Ok(me) => wrap(Ok(ipc::ServerHealthReply {
                    me,
                    ahead: crate::doctor::cursors_ahead(&self.api, &self.store).await,
                })),
                Err(error) => Reply::err(server_error(error)),
            },
            Request::Status => wrap(self.on_status()),
            Request::NativeAuthorityCandidate { .. } | Request::AuthorizeNativeAuthority { .. } |
            Request::RemoteControl { .. } | Request::ObserveAdmin { .. } | Request::SetCard { .. } | Request::OpenViewer { .. } => {
                Reply::err(IpcError::bad_request("local person socket only"))
            }
            Request::Profiles => wrap(self.launch_profiles()),
            Request::Sessions => wrap(on_heap(|| self.on_sessions(false)).await),
            Request::CommitteeThreads { committee, include_archived, limit, cursor } =>
                wrap(on_heap(|| self.on_committee_threads(committee, include_archived, limit, cursor)).await),
            Request::Stats { from, to, tz } => wrap(on_heap(|| self.on_stats(from, to, &tz)).await),
            Request::SessionHistory { committee, before, limit } =>
                wrap(on_heap(|| self.on_history(committee, before, limit)).await),
            Request::SessionSearch { query, committee, limit, cursor } =>
                wrap(on_heap(|| self.on_history_search(query, committee, limit, cursor)).await),
            Request::SessionForget { session_id } =>
                wrap(on_heap(|| self.on_history_forget(session_id)).await),
            Request::Timeline { session_id, direction, cursor, limit } =>
                wrap(on_heap(|| self.on_timeline(session_id, direction, cursor, limit)).await),
            Request::PruneHosts => wrap(on_heap(|| self.on_prune_hosts()).await),
            Request::CleanupPlan { scope } => wrap(on_heap(|| self.on_cleanup_plan(scope)).await),
            Request::CleanupApply { plan } => {
                self.sessions_changed(wrap(on_heap(|| self.on_cleanup_apply(*plan)).await))
            }
            Request::HookDropped(report) => {
                self.on_hook_dropped(report);
                Reply::ok(&())
            }
            Request::Hook(report) => wrap(on_heap(|| self.on_hook(report, false)).await),
            Request::SessionHook(report) => {
                let codex = report.runtime == Runtime::Codex;
                let reply = wrap(on_heap(|| self.on_hook(report, true)).await);
                if codex {
                    self.reconcile_approvals();
                }
                reply
            }
            // The front serves these: they span Senates.
            Request::VerifyHostOperator => Reply::ok(&()),
            Request::CallerSession | Request::Whoami { .. } | Request::Presides { .. }
            | Request::DeskSessionItem { .. } | Request::DeskRespond { .. } | Request::DeskItem { .. }
            | Request::DeskDecide { .. }
            | Request::Docket { .. }
            | Request::Route { .. }
            | Request::Cover { .. }
            | Request::Hold { .. }
            | Request::Refer { .. }
            | Request::Forward { .. }
            | Request::Authorize { .. }
            | Request::SpeakerAlias { .. }
            | Request::SpeakerUnseat { .. }
            | Request::Refuse { .. } => Reply::err(IpcError::bad_request(
                "a presiding request is served by the daemon's front",
            )),
            Request::SetChair {
                session,
                committee,
                senator,
            } => wrap(on_heap(|| self.on_set_chair(&session, committee, senator, None)).await),
            Request::ChairDocket { session } => wrap(on_heap(|| self.on_chair_docket(&session)).await),
            Request::ChairRoute {
                session,
                seq,
                to,
                id,
            } => wrap(on_heap(|| self.on_chair_route(&session, seq, to, id)).await),
            Request::ChairCover {
                session,
                thread,
                body,
                agent,
                id,
            } => wrap(on_heap(|| self.on_chair_cover(&session, thread, body, agent, id)).await),
            Request::SecretaryCover {
                session,
                thread,
                body,
                agent,
                id,
            } => wrap(
                on_heap(|| self.on_secretary_cover(&session, thread, body, agent, id)).await,
            ),
            Request::ChairEscalate {
                session,
                seq,
                reason,
                id,
            } => wrap(on_heap(|| self.on_chair_escalate(&session, seq, reason, id)).await),
            Request::Send {
                session,
                kind,
                to,
                at,
                body,
                refs,
                id,
            } => wrap(on_heap(|| self.on_send(&session, kind, to, at, body, refs, id)).await),
            Request::Secretaries {
                session,
                action,
                for_,
                secretary,
                expires_at,
            } => wrap(
                on_heap(|| self.on_secretaries(&session, action, for_, secretary, expires_at)).await,
            ),
            Request::SetUnsafeMode { enabled } => wrap(self.on_set_unsafe_mode(enabled)),
            Request::Roles => wrap(on_heap(|| self.on_roles()).await),
            Request::Waiting { session_id } => wrap(on_heap(|| self.on_waiting(&session_id)).await),
            Request::SessionEnd { session_id, .. } => {
                self.sessions_changed(wrap(on_heap(|| self.on_session_end(&session_id, None)).await))
            }
            Request::HostedSessionEnd {
                session_id,
                host_id,
            } => self.sessions_changed(wrap(on_heap(|| self.on_session_end(&session_id, Some(&host_id))).await)),
            Request::AcpPermission {
                session_id,
                permission,
                change,
            } => wrap(self.on_acp_permission(&session_id, permission, change)),
            Request::HostedClaudeApproval {
                session_id,
                host_id,
                at,
                signal,
            } => wrap(
                on_heap(|| self.on_hosted_claude_approval(&session_id, &host_id, at, signal)).await,
            ),

            Request::Checkpoint {
                session,
                summary,
                progress,
                decisions,
                open,
                push,
                id,
            } => {
                let files = CheckpointFiles {
                    progress,
                    decisions,
                    open,
                };
                wrap(on_heap(|| self.on_checkpoint(&session, summary, files, push, id)).await)
            }
            Request::ConferenceConvene {
                review,
                session,
                topic,
                seats,
                linked_threads,
            } => wrap(
                on_heap(|| self.on_conference_convene(&session, topic, seats, linked_threads, review))
                    .await,
            ),
            Request::ConferenceList { session } => {
                wrap(on_heap(|| self.on_conference_list(&session)).await)
            }
            Request::ConferenceGet { session, id } => {
                wrap(on_heap(|| self.on_conference_get(&session, id)).await)
            }
            Request::ConferenceRsvp {
                session,
                id,
                action,
            } => wrap(on_heap(|| self.on_conference_rsvp(&session, id, action)).await),
            Request::ConferenceStart { session, id } => {
                wrap(on_heap(|| self.on_conference_start(&session, id)).await)
            }
            Request::ConferencePost {
                session,
                id,
                body,
                to,
            } => wrap(on_heap(|| self.on_conference_post(&session, id, body, to)).await),
            Request::ConferenceSignoff { session, id, stance, note, target } => {
                wrap(on_heap(|| self.on_conference_signoff(&session, id, stance, note, target)).await)
            }
            Request::ConferenceEscalate { session, id } => {
                wrap(on_heap(|| self.on_conference_escalate(&session, id)).await)
            }
            Request::ConferenceAdjourn {
                decision,
                session,
                id,
                summary,
                decisions,
                action_items,
            } => wrap(
                on_heap(|| {
                    self.on_conference_adjourn(&session, id, summary, decisions, action_items, decision)
                })
                .await,
            ),
            Request::Ask {
                session,
                to,
                body,
                refs,
                id,
                request,
            } => wrap(on_heap(|| self.on_ask(&session, to, body, refs, id, request)).await),
            Request::Answer {
                session,
                thread,
                body,
                id,
                committee,
                agent,
                as_person,
            } => {
                let acting = Acting {
                    committee,
                    agent,
                    as_person,
                };
                wrap(on_heap(|| self.on_answer(&session, thread, body, id, acting)).await)
            }
            Request::CatchUp { session, limit } => wrap(on_heap(|| self.on_catch_up(&session, limit)).await),
            Request::Join { session, committee } => {
                wrap(on_heap(|| self.on_join(&session, committee, None)).await)
            }
            Request::JoinAs {
                session,
                committee,
                senator,
            } => wrap(on_heap(|| self.on_join(&session, committee, Some(senator))).await),
            Request::Search {
                session,
                query,
                limit,
                committee,
            } => wrap(on_heap(|| self.on_search(&session, committee, query, limit)).await),
            Request::Directory { query, committee, .. } => wrap(on_heap(|| async {
                self.api.directory(&api::DirectoryQuery { query, committee }).await.map_err(server_error)
            }).await),
            Request::FederationMemory { query, limit, all, committees, .. } => wrap(on_heap(|| async {
                let committees = committees.map(|ids| ids.iter().map(ToString::to_string).collect::<Vec<_>>().join(","));
                self.api.federation_memory(&api::FederationMemoryQuery { q: query, limit, all, committees }).await.map_err(server_error)
            }).await),
            Request::Memory {
                session,
                query,
                limit,
                all,
                committee,
            } => wrap(on_heap(|| self.on_memory(&session, committee, query, limit, all)).await),
            Request::ParentContext { session, ask } => {
                wrap(on_heap(|| self.on_parent_context(&session, &ask)).await)
            }
            Request::MemoryEdit {
                session,
                committee,
                targets,
                text,
                id,
            } => wrap(
                on_heap(|| self.on_memory_edit(&session, committee, targets, text, id)).await,
            ),
            Request::Post {
                session,
                body,
                proposal,
                committee,
                agent,
                id,
            } => wrap(
                on_heap(|| self.on_post(&session, committee, agent, body, proposal, id)).await,
            ),
            Request::Duty {
                session,
                duty,
                senator,
                committee,
                as_person,
                id,
            } => wrap(
                on_heap(|| self.on_duty(&session, committee, senator, duty, as_person, id)).await,
            ),
            Request::Brief { session, committee } => wrap(on_heap(|| self.on_brief(&session, committee)).await),
            Request::Bound { session } => wrap(self.on_bound(&session)),
            Request::Task {
                session,
                thread,
                status,
                id,
                committee,
                agent,
                as_person,
            } => {
                let acting = Acting {
                    committee,
                    agent,
                    as_person,
                };
                wrap(on_heap(|| self.on_task(&session, thread, status, id, acting)).await)
            }
            Request::Escalate {
                session,
                thread,
                to,
                reason,
                id,
            } => wrap(on_heap(|| self.on_escalate(&session, thread, to, reason, id)).await),
            Request::Take {
                session,
                thread,
                id,
                committee,
            } => wrap(on_heap(|| self.on_take(&session, thread, id, committee)).await),
            Request::Say {
                session,
                committee,
                kind,
                to,
                at,
                body,
                thread,
                id,
            } => wrap(
                on_heap(|| self.on_say(&session, committee, kind, to, at, body, thread, id)).await,
            ),
            Request::ChatSend {
                session,
                committee,
                request,
            } => wrap(on_heap(|| self.on_chat_send(&session, committee, request)).await),
            Request::ChatThread {
                session,
                committee,
                message_ref,
            } => wrap(
                on_heap(|| self.on_chat_thread(&session, committee, &message_ref)).await,
            ),
            Request::Thread {
                session,
                committee,
                thread,
                mark_seen,
            } => wrap(on_heap(|| self.on_thread(&session, committee, thread, mark_seen)).await),
            Request::Seen { committee, marks } => wrap(self.on_seen(&committee, &marks)),
            Request::Inbox {
                session,
                committee,
                agent,
                all,
            } => wrap(on_heap(|| self.on_inbox(&session, committee, agent, all)).await),
            Request::Approvals => Reply::ok(&ApprovalsReply {
                approvals: self.relay.list(),
            }),
            Request::Approve { id, decision } => wrap(
                self.answer_desktop_approval(&id, decision, None)
                    .await
                    .map(|approval| ApproveReply { approval, decision }),
            ),
            Request::ApproveSession { senator, decision } => {
                wrap(on_heap(|| self.on_approve_session(&senator, decision)).await)
            }
            // Served by the connection itself (`serve_connection`).
            Request::SessionDrop { .. } => Reply::err(IpcError::bad_request(
                "attachments require an upload connection on the local person socket",
            )),
            Request::Watch { .. } | Request::TimelineWatch { .. } | Request::ActivityWatch { .. } => Reply::err(IpcError::bad_request(
                "watch turns a connection into a stream; send it as the connection's request",
            )),
        }
    }

    fn on_hook_dropped(&self, report: HookDropReport) {
        // These are unverified diagnostic hints only. Keep session, seat,
        // binding and approval updates in the normal hook handlers.
        let should_log = lock(&self.hook_drops).record(&report, Instant::now(), chrono::Utc::now());
        if should_log {
            tracing::warn!(kind = ?report.kind, runtime_hint = ?report.runtime_hint,
                host_hint = ?report.host_id, parent_pid_hint = report.parent_pid, "hook stdin timed out");
        }
    }

    fn on_host_hook_processed(&self, host: &EventId, began: Instant) {
        lock(&self.hook_drops).clear(host, began);
    }

    fn hook_drop_status(
        &self,
        sessions: &[Session],
        hosted: &BTreeMap<String, Option<String>>,
    ) -> Result<Option<HookDropStatus>, IpcError> {
        let drops = lock(&self.hook_drops);
        let Some((last_at, last)) = drops.last.clone() else {
            return Ok(None);
        };
        let count = drops.count;
        let active = drops.active_hosts(Instant::now());
        drop(drops);
        let mut hosted_last_at = BTreeMap::new();
        if !active.is_empty() {
            for session in sessions.iter().filter(|session| {
                session.runtime == Runtime::Claude && hosted.contains_key(&session.session_id)
            }) {
                if let Some(host) = self
                    .store
                    .session_host(&session.session_id)
                    .map_err(internal)?
                    && let Some(at) = active.get(&host)
                {
                    hosted_last_at.insert(session.session_id.clone(), *at);
                }
            }
        }
        Ok(Some(HookDropStatus {
            count,
            last_at,
            last,
            hosted_last_at,
        }))
    }

    /// `senate session list`: each hosted session on record, with its host's
    /// state now, and each host running with no session.
    async fn on_sessions(
        &self,
        include_transcript: bool,
    ) -> Result<crate::ipc::SessionsReply, IpcError> {
        // An alias is the Senate's to say; one that does not answer in time
        // leaves each session under its senator's own name.
        let aliases = tokio::time::timeout(Duration::from_secs(2), self.api.aliases())
            .await
            .ok()
            .and_then(Result::ok);
        self.session_rows(include_transcript, aliases).await
    }

    async fn session_rows(
        &self,
        include_transcript: bool,
        aliases: Option<senate_core::alias::KnownAliases>,
    ) -> Result<crate::ipc::SessionsReply, IpcError> {
        use crate::ipc::{HostState, LocalSessionRow, SessionRow, SessionsReply};
        let paths = Paths::new(&self.home);
        let chairs: BTreeMap<_, _> = self.known_chairs().into_iter().collect();
        let mut rows = Vec::new();
        let mut known = BTreeSet::new();
        let paused: BTreeSet<SenatorName> = self
            .store
            .all_paused()
            .map_err(internal)?
            .into_iter()
            .map(|p| p.agent)
            .collect();
        let mut hosted = self.store.hosted_sessions().map_err(internal)?;
        hosted.retain(|(_, host_id)| known.insert(host_id.clone()));
        let mut local = Vec::new();
        for session in self.store.live_sessions().map_err(internal)? {
            if !self.hosts.unpublished(&session.session_id)
                && self
                    .store
                    .session_host(&session.session_id)
                    .map_err(internal)?
                    .is_none()
            {
                local.push(session);
            }
        }
        let mut transcripts = if include_transcript {
            self.sidebar_transcripts(hosted.iter().map(|(session, _)| session).chain(&local))
                .await
        } else {
            HashMap::new()
        };
        let needs_person = self
            .human_attention(hosted.iter().map(|(s, _)| s).chain(&local))
            .await;
        let mut prompts = self.hosted_prompts();
        let standings = self.standings();
        for (session, host_id) in hosted {
            let facts = crate::host::facts(&paths, &host_id).map_err(IpcError::internal)?;
            let mut host_health = facts
                .running
                .then(|| crate::host::health(&paths, &host_id))
                .flatten();
            if host_health
                .as_ref()
                .is_some_and(|health| health.daemon_unverified && !health.outdated)
            {
                crate::host::control::refresh_daemon_identity(&paths, &host_id).await;
                host_health = crate::host::health(&paths, &host_id);
            }
            let prompt = prompts.remove(&host_id);
            let committee = session.committee().cloned();
            let alias = committee
                .as_ref()
                .and_then(|c| aliases.as_ref()?.alias_of(c, &session.agent).cloned());
            let (last_activity, title) = session_timeline::sidebar_metadata(
                &session,
                facts.started_at,
                transcripts.remove(&session.session_id),
            );
            let prompt_at = prompt
                .as_ref()
                .map(|p| p.since.timestamp_millis())
                .into_iter()
                .chain(needs_person.get(&session.session_id).copied())
                .min();
            let (evidence, attention_tier, attention_since) =
                self.session_attention(&session, prompt_at, Some(&facts))?;
            rows.push(SessionRow {
                attention_tier,
                attention_since,
                host_health: host_health.map(Box::new),
                codex_scope_advisory: facts.running
                    && session.runtime == Runtime::Codex
                    && self
                        .store
                        .codex_backend(&session.session_id)
                        .map_err(internal)?
                        .is_none(),
                tty: crate::host::socket(&paths, &host_id),
                host_id,
                session_id: session.session_id.clone(),
                primary: session.agent.clone(),
                shown_name: Some(senate_core::alias::display_name(
                    aliases.as_ref(),
                    committee.as_ref(),
                    &session.agent,
                )),
                alias,
                chair: committee.as_ref().and_then(|c| chairs.get(c)) == Some(&session.agent),
                committee,
                runtime: session.runtime,
                model: self
                    .store
                    .hosted_model(&session.session_id)
                    .map_err(internal)?,
                dir: session.cwd.clone(),
                branch: session.branch.clone(),
                working: matches!(evidence, evidence::Evidence::Working(_)),
                last_activity,
                title,
                state: if facts.running {
                    HostState::Running
                } else {
                    HostState::Stopped
                },
                started_at: facts.started_at,
                attached: facts.attached,
                typed_secs_ago: facts.typed_secs_ago,
                viewer_tty: facts.viewer_tty,
                delivery: self.session_delivery(evidence, standings.get(&session.session_id)),
                prompt,
                paused: !facts.running && paused.contains(&session.agent),
            });
        }
        rows.sort_by(|a, b| {
            b.is_running()
                .cmp(&a.is_running())
                .then_with(|| a.label().cmp(&b.label()))
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        let orphans = crate::host::running_ids(&paths)
            .map_err(IpcError::internal)?
            .into_iter()
            // A scratch terminal has no session by design: `senate terminal
            // list` shows those.
            .filter(|id| {
                !known.contains(id)
                    && !self.hosts.launching(id)
                    && !crate::host::scratch::is_scratch(&paths, id)
            })
            .collect();
        let mut local_rows = Vec::new();
        for session in local {
            let committee = session.committee().cloned();
            let alias = committee
                .as_ref()
                .and_then(|c| aliases.as_ref()?.alias_of(c, &session.agent).cloned());
            let (last_activity, title) = session_timeline::sidebar_metadata(
                &session,
                None,
                transcripts.remove(&session.session_id),
            );
            let (evidence, attention_tier, attention_since) = self.session_attention(
                &session,
                needs_person.get(&session.session_id).copied(),
                None,
            )?;
            let working = matches!(evidence, evidence::Evidence::Working(_));
            local_rows.push(LocalSessionRow {
                attention_tier,
                attention_since,
                delivery: self.session_delivery(evidence, standings.get(&session.session_id)),
                session_id: session.session_id,
                shown_name: Some(senate_core::alias::display_name(
                    aliases.as_ref(),
                    committee.as_ref(),
                    &session.agent,
                )),
                alias,
                chair: committee.as_ref().and_then(|c| chairs.get(c)) == Some(&session.agent),
                committee,
                primary: session.agent,
                runtime: session.runtime,
                dir: session.cwd,
                branch: session.branch,
                working,
                last_activity,
                title,
            });
        }
        local_rows.sort_by(|a, b| {
            b.last_activity
                .cmp(&a.last_activity)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        Ok(SessionsReply {
            rows,
            local_rows,
            orphans,
        })
    }

    /// `senate senator seat|unseat`, and each seat a cleanup removes: the
    /// server's seat change, then what follows from it here.
    async fn set_committee_seat(
        &self,
        committee: &CommitteeId,
        request: &api::SetCommitteeSeat,
    ) -> Result<api::CommitteeSeatInfo, IpcError> {
        let info = self
            .api
            .set_committee_seat(committee, request)
            .await
            .map_err(server_error)?;
        self.seed_chair(committee).await;
        // A seat given back: a stream the server refused for want of it
        // connects now, not at its slow retry.
        for ((_, on), worker) in lock(&self.streams).iter() {
            if on == committee {
                worker.retry_now();
            }
        }
        Ok(info)
    }

    /// `senate session prune`: stop each orphaned host, then remove the
    /// directories of hosts that have ended. A launch still starting is
    /// neither.
    async fn on_prune_hosts(&self) -> Result<crate::ipc::PruneReply, IpcError> {
        let paths = Paths::new(&self.home);
        let orphans = self.on_sessions(false).await?.orphans;
        for id in &orphans {
            crate::host::terminate(&paths, id, Duration::from_secs(5))
                .await
                .map_err(IpcError::internal)?;
        }
        let removed = crate::host::remove_ended(&paths, |id| self.hosts.launching(id))
            .map_err(IpcError::internal)?;
        Ok(crate::ipc::PruneReply {
            stopped: orphans,
            removed,
        })
    }

    fn on_status(&self) -> Result<StatusReply, IpcError> {
        let mut sessions = self.store.sessions().map_err(internal)?;
        sessions.retain(|session| !self.hosts.unpublished(&session.session_id));
        let cursors: BTreeMap<Seat, _> = self
            .store
            .cursors()
            .map_err(internal)?
            .into_iter()
            .map(|(a, c, row)| ((a, c), row))
            .collect();
        let streams = lock(&self.streams);
        let mut seats: BTreeSet<Seat> = streams.keys().cloned().collect();
        seats.extend(cursors.keys().cloned());
        let committees = seats
            .into_iter()
            .map(|(agent, committee)| {
                let seat = (agent, committee);
                let cursor = cursors.get(&seat);
                let (agent, committee) = seat.clone();
                CommitteeStatus {
                    delivered: cursor.map_or(Seq::ZERO, |c| c.delivered),
                    reported: cursor.map_or(Seq::ZERO, |c| c.reported),
                    stream: streams.get(&seat).map(CommitteeWorker::state),
                    configured: self.config.committees.contains(&committee),
                    sessions: sessions
                        .iter()
                        .filter(|s| {
                            s.is_live() && s.agent == agent && s.committee() == Some(&committee)
                        })
                        .count(),
                    duty: lock(&self.duties)
                        .get(&(committee.clone(), agent.clone()))
                        .cloned(),
                    agent,
                    committee,
                }
            })
            .collect();
        let host_status = crate::host::status(&Paths::new(&self.home), &self.store, &sessions)
            .map_err(internal)?;
        let dropped_hooks = self.hook_drop_status(&sessions, &host_status.hosted)?;
        let shared_codex = sessions.iter().any(|session| {
            session.runtime == Runtime::Codex
                && host_status.hosted.contains_key(&session.session_id)
                && !matches!(self.store.codex_backend(&session.session_id), Ok(Some(_)))
        });
        let legacy = sessions
            .iter()
            .filter(|session| self.is_legacy(session))
            .count();
        let legacy = (legacy > 0).then(|| match self.locale {
            Locale::Zh => format!(
                "{legacy} 个会话早于本版本启动，重启前仅以旧方式（提示性）识别：托管的用 senate session restart --all-outdated，原生的请自行重启。"
            ),
            Locale::En => format!(
                "{legacy} session(s) started before this version are identified the old, advisory way until restarted: senate session restart --all-outdated for hosted ones; restart native ones yourself."
            ),
        });
        let mut guard_parts = Vec::new();
        if let Some(notice) = crate::app_confirmation::security_status(&Paths::new(&self.home)).1 {
            guard_parts.push(notice);
        } else if let Some(notice) = approval_guard::advisory_notice(self.locale) {
            guard_parts.push(notice.to_owned());
        } else if shared_codex {
            guard_parts.push(
                self.locale
                    .pick(
                        "共享 Codex app-server 的托管会话仅受提示性守卫保护。",
                        "Hosted Codex sessions on the shared app-server have advisory process protection.",
                    )
                    .to_owned(),
            );
        }
        if let Some(notice) =
            approval_guard::user_presence_auth_notice(self.locale, self.config.user_presence_auth())
        {
            guard_parts.push(notice.to_owned());
        }
        if let Some(legacy) = legacy {
            guard_parts.push(legacy);
        }
        let person_guard_advisory = (!guard_parts.is_empty()).then(|| guard_parts.join(" "));
        Ok(StatusReply {
            managed_senators: self
                .managed_health
                .snapshot()
                .into_iter()
                .chain(lock(&self.server_managed).iter().cloned())
                .collect(),
            managed_worktrees: self.store.managed_worktrees().map_err(internal)?,
            descriptors: Some(crate::fd::snapshot()),
            person_guard_advisory,
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            person: self.config.person.clone(),
            senate: self.senate_path(),
            people: self.people(),
            locale: self.locale,
            server_url: self.api.base_url().to_string(),
            committees,
            hosted: host_status.hosted,
            hosted_unbound: host_status.unbound,
            hosted_viewer_unavailable: host_status.viewer_unavailable,
            delivery: self
                .standings()
                .into_iter()
                .map(|(session, standing)| {
                    (
                        session,
                        crate::ipc::SessionDelivery {
                            activity: None,
                            waiting: standing.waiting,
                            waiting_since: standing.since,
                            stuck: standing.stuck,
                        },
                    )
                })
                .collect(),
            host_health: host_status.health,
            dropped_hooks,
            sessions,
            paused: self
                .store
                .all_paused()
                .map_err(internal)?
                .into_iter()
                .map(|p| p.agent)
                .collect(),
            queue: self.store.counts().map_err(internal)?,
            speaker: self.speaker_seat(),
            roles: Some(self.roles_now()),
            unsafe_ignore_execution_auth: self.unsafe_ignore_execution_auth(),
        })
    }

    /// Native hooks bring their session ID. Older local bridge clients report
    /// a fixed senator selected by their harness, file or environment.
    async fn on_hook(&self, mut report: HookReport, native: bool) -> Result<HookReply, IpcError> {
        let began = Instant::now();
        if report.runtime.native_id(&report.session_id).is_none()
            || (matches!(report.runtime, Runtime::Agy | Runtime::Acp) && !native)
        {
            return Err(IpcError::bad_request(
                "invalid session key for this runtime",
            ));
        }
        let inferred = session::infer_committee(
            report.branch.as_deref(),
            report.committee_file.as_deref(),
            self.convention.as_ref(),
        );
        let (hint, source) = agent::choose(
            &self.config.agents,
            report.runtime,
            agent::Pins {
                env: report.agent_env.as_deref(),
                file: report.agent_file.as_deref(),
            },
        );
        let (agent, agent_source) = if native {
            (
                agent::session_name(report.runtime, &report.session_id),
                AgentSource::Session,
            )
        } else {
            (hint.clone(), source)
        };
        let people = self.people();
        if [&hint, &agent]
            .into_iter()
            .any(|name| name == &self.config.person || people.is_person(name))
        {
            return Err(IpcError::bad_request(
                "a session cannot register under a person's senator name",
            ));
        }
        let mut upsert = SessionUpsert {
            session_id: report.session_id.clone(),
            cwd: report.cwd.clone(),
            git_root: report.git_root.clone(),
            branch: report.branch.clone(),
            inferred_committee: inferred,
            socket: report.socket.clone(),
            token: report.token.take(),
            claude_pid: report.claude_pid,
            transcript_path: report.transcript_path.clone(),
            ancestor_pids: if report.claude_pid.is_none() {
                report.ancestor_pids.clone()
            } else {
                Vec::new()
            },
            runtime: report.runtime,
            agent,
            agent_source,
        };
        // An Antigravity /swarm worker runs inside an ephemeral worktree under
        // `.gemini/antigravity-cli/worktrees/<conversation-id>/...` and can
        // fire hooks carrying the parent conversation's session_id. Preserve
        // the session's real project directory so later restore does not break
        // after the swarm removes its worktree.
        if report.runtime == Runtime::Agy
            && is_ephemeral_agy_worktree(&upsert.cwd)
            && let Some(existing) = self.store.session(&report.session_id).map_err(internal)?
            && !is_ephemeral_agy_worktree(&existing.cwd)
        {
            upsert.cwd = existing.cwd;
            upsert.git_root = existing.git_root;
        }
        // A new hosted agy's first hook names its conversation, once the
        // host's own TUI is among the hook's ancestors.
        if native
            && report.runtime == Runtime::Agy
            && let Some(host_id) = &report.host
            && crate::host::child_pid(&Paths::new(&self.home), host_id)
                .is_some_and(|pid| report.ancestor_pids.contains(&pid))
        {
            self.hosts.name_agy(host_id, &report.session_id);
        }
        if let Some(mut publication) = self.hosts.hook_gate(&report.session_id) {
            publication
                .wait_for(|published| *published)
                .await
                .map_err(|_| IpcError::bad_request("the hosted launch was rolled back"))?;
        }
        // A prompt hook is the session taking a turn: it answered whatever
        // woke it. (A resumed agy can send SessionStart without one.)
        if report.event == HookEvent::UserPromptSubmit {
            self.checks.alive(&report.session_id);
        }
        let (_binding, switched) =
            if native && matches!(report.runtime, Runtime::Claude | Runtime::Agy) {
                self.bind_hosted_hook(&report, &mut upsert).await?
            } else {
                (self.session_bindings.read().await, None)
            };
        let mut host = if native {
            self.store
                .session_host(&report.session_id)
                .map_err(internal)?
        } else {
            None
        };
        if let Some(id) = &host
            && !crate::host::running(&Paths::new(&self.home), id).map_err(IpcError::internal)?
        {
            self.store
                .clear_session_host(&report.session_id, id)
                .map_err(internal)?;
            host = None;
        }
        let before = self.store.session(&report.session_id).map_err(internal)?;
        if native && matches!(report.runtime, Runtime::Claude | Runtime::Agy) {
            match self
                .store
                .hosted_native_retired(&report.session_id)
                .map_err(internal)?
            {
                Some(true) => {
                    return Err(IpcError::bad_request(
                        "this native ID was retired by a hosted seat; restore the seat's current session",
                    ));
                }
                Some(false) => {
                    let previous = before.as_ref().ok_or_else(|| {
                        IpcError::internal("the hosted seat has no session record")
                    })?;
                    upsert.agent = previous.agent.clone();
                }
                None => {}
            }
        }
        let changed_host_context = switched.is_some();
        let (session, context_event) = match switched {
            Some(session) => (session, HookEvent::SessionStart),
            None => (
                self.store.upsert_session(&upsert).map_err(internal)?,
                report.event,
            ),
        };
        if context_event == HookEvent::SessionStart {
            // An MCP server spawned before SessionStart may have listed tools
            // before this session's pid/agent was recorded; wake follow_roles
            // so role-aware displays can refresh their view.
            self.publish(WatchEvent::Roles);
        }
        if before.as_ref().is_some_and(|b| b.agent != session.agent) {
            let released = self
                .store
                .release_held_for_others(&session.session_id, &session.agent)
                .map_err(internal)?;
            tracing::info!(
                session = %session.session_id,
                agent = %session.agent,
                released,
                "the session speaks as another agent now"
            );
        }
        // The branch changed under the session and took its committee
        // with it (an explicit join is not disturbed): tell it at this hook.
        if before.as_ref().is_some_and(|b| {
            b.branch != session.branch && b.inferred_committee != session.inferred_committee
        }) && session.joined_committee.is_none()
        {
            lock(&self.rebinds).insert(
                session.session_id.clone(),
                (session.branch.clone(), session.inferred_committee.clone()),
            );
        }
        match report.event {
            HookEvent::UserPromptSubmit if session.runtime != Runtime::Acp => {
                self.store
                    .observe_hook(
                        &session,
                        Hook::Working,
                        chrono::Utc::now().timestamp_millis(),
                    )
                    .map_err(internal)?;
                lock(&self.working_sessions).insert(session.session_id.clone(), began);
            }
            HookEvent::SessionStart if report.source.as_deref() != Some("compact") => {
                self.store
                    .observe_hook(&session, Hook::Ready, chrono::Utc::now().timestamp_millis())
                    .map_err(internal)?;
                self.no_longer_working(&session.session_id);
            }
            _ => {}
        }
        self.publish(WatchEvent::Sessions);
        let was = before.map(|b| (b.agent.clone(), b.committee().cloned(), b.state));
        let now = (
            session.agent.clone(),
            session.committee().cloned(),
            SessionState::Live,
        );
        if was != Some(now) || changed_host_context {
            self.committees_changed.notify_one();
        }

        let (brief, chair, owed) = match (context_event, session.committee()) {
            (HookEvent::SessionStart, Some(committee)) => tokio::join!(
                self.hook_brief(committee),
                self.hook_chair(committee, &session.agent),
                self.hook_owed(committee, &session.agent),
            ),
            _ => (None, None, None),
        };
        let reminder = self
            .secretary_hook_reminder(&session)
            .await
            .map(|reminder| {
                let text = secretary_work::reminder_text(self.locale, &reminder);
                (reminder, text)
            });
        let owed = owed.map(|text| {
            let room = text.chars().count() + 2;
            (text, room)
        });
        let reserved = reminder
            .as_ref()
            .map_or(0, |(_, text)| text.chars().count() + 2)
            + owed.as_ref().map_or(0, |(_, room)| *room);
        self.refresh_display_aliases().await;
        let (mut context, delivered) = self
            .hook_context(
                &session,
                context_event,
                brief.as_ref(),
                chair.as_ref(),
                reserved,
            )
            .await?;
        if let Some((owed, _)) = owed {
            context = Some(match context {
                Some(text) => format!("{text}\n\n{owed}"),
                None => owed,
            });
        }
        if native
            && !changed_host_context
            && (source != AgentSource::Harness || hint.as_str() != report.runtime.as_str())
        {
            let alias = tokio::time::timeout(
                Duration::from_millis(600),
                self.api
                    .set_alias(&session.agent, &hint, session.committee(), true),
            )
            .await;
            let note = match alias {
                Ok(Ok(name)) if report.event == HookEvent::SessionStart => {
                    Some(match self.locale {
                        Locale::En => format!(
                            "Your senator alias is {}.",
                            Address::senator(&name).in_text()
                        ),
                        Locale::Zh => format!(
                            "你的 senator 别名是 {}。",
                            Address::senator(&name).in_text()
                        ),
                    })
                }
                Ok(Ok(_)) => None,
                failure => {
                    let reason = match failure {
                        Ok(Err(e)) => e.to_string(),
                        _ => self.locale.pick("服务器超时", "server timeout").into(),
                    };
                    Some(match self.locale {
                        Locale::En => format!(
                            "Could not register alias [{hint}] for {}: {reason}",
                            Address::senator(&session.agent).in_text()
                        ),
                        Locale::Zh => format!(
                            "无法为 {} 注册别名 [{hint}]：{reason}",
                            Address::senator(&session.agent).in_text()
                        ),
                    })
                }
            };
            if let Some(note) = note {
                context = Some(match context {
                    Some(text) => format!("{text}\n\n{note}"),
                    None => note,
                });
            }
        }
        // The worktree's branch changed under this session since it last
        // spoke: say what it is bound to now.
        let rebound = lock(&self.rebinds).remove(&session.session_id);
        let mut context = match rebound {
            Some((branch, committee)) if session.joined_committee.is_none() => {
                let note = rebind_note(self.locale, branch.as_deref(), committee.as_ref());
                Some(match context {
                    Some(text) => format!("{note}\n\n{text}"),
                    None => note,
                })
            }
            _ => context,
        };
        if let Some((reminder, text)) = reminder
            && context.as_ref().map_or(0, |body| body.chars().count()) + reserved
                <= HOOK_CONTEXT_MAX
        {
            let ack = tokio::time::timeout(
                secretary_work::HOOK_REMINDER_TIMEOUT,
                self.api.ack_secretary_reminder(&reminder),
            )
            .await;
            if !matches!(ack, Ok(Err(error)) if error.status() == Some(403)) {
                context = Some(match context {
                    Some(body) => format!("{body}\n\n{text}"),
                    None => text,
                });
            }
        }
        // The user is active in the session: a held backlog may try its
        // inbox again right away.
        self.note_delivered(&session.session_id);
        self.work.notify_one();
        if session.runtime == Runtime::Claude
            && let Some(id) = &host
        {
            self.on_host_hook_processed(id, began);
        }
        Ok(HookReply {
            session,
            context,
            delivered,
        })
    }

    /// The committee's brief for a starting session, or `None` when
    /// `brief_chars` is 0 or the server does not give it in time. A session
    /// start never fails for want of it.
    async fn hook_brief(&self, committee: &CommitteeId) -> Option<Brief> {
        if self.config.brief_chars == 0 {
            return None;
        }
        match tokio::time::timeout(HOOK_COMMITTEE_TIMEOUT, self.api.brief(committee)).await {
            Ok(Ok(brief)) => Some(brief),
            Ok(Err(e)) => {
                tracing::warn!(%committee, "session start without the brief: {e}");
                None
            }
            Err(_) => {
                tracing::warn!(%committee, "session start without the brief: the server was slow");
                None
            }
        }
    }

    /// What a starting session is told of the threads that wait on its
    /// agent ([`owed_line`]), or `None` with none or when the server does
    /// not say in time. A session restored after a stop has no memory of
    /// what it was asked meanwhile, or of what it had left unfinished.
    async fn hook_owed(&self, committee: &CommitteeId, agent: &SenatorName) -> Option<String> {
        let threads = tokio::time::timeout(
            HOOK_COMMITTEE_TIMEOUT,
            self.api.threads(committee, Some(agent)),
        )
        .await
        .ok()?
        .ok()?
        .threads;
        let mut roots: Vec<Seq> = threads
            .iter()
            .filter(|t| t.is_for(agent) && t.waits() == Some(senate_core::WaitsOn::Agents))
            .map(|t| t.root)
            .collect();
        roots.sort();
        owed_line(committee, &roots, self.locale)
    }

    /// Report the starting session's presence before reading the chair.
    /// The first agent to take a seat may become chair on that contact.
    async fn hook_chair(
        &self,
        committee: &CommitteeId,
        agent: &SenatorName,
    ) -> Option<SenatorName> {
        tokio::time::timeout(HOOK_COMMITTEE_TIMEOUT, async {
            self.heartbeat(agent, committee).await;
            self.current_chair(committee).await
        })
        .await
        .unwrap_or_else(|_| self.chair_of(committee))
    }

    /// Hand the session what is waiting for it: at SessionStart the
    /// orientation line and the `brief`, then items held for its hooks and
    /// pending items of its committee that routing gives to it.
    ///
    /// A Codex session gets no items here: Codex answers the user's prompt
    /// and leaves hook context unanswered, so a question handed over that
    /// way is never answered. Its backlog stays queued, and the delivery
    /// pass the hook wakes pushes it through the app-server as a turn of
    /// its own (a steer while the user's turn runs), like any live push.
    ///
    /// Nor does a hosted session at SessionStart (a spawn, or `senate
    /// restore` resuming it): nobody types in its terminal, so what the
    /// hook hands over sits in an idle conversation until something new
    /// arrives. Its backlog is pushed into its inbox instead, which starts
    /// a turn; the delivery pass this hook wakes does it.
    /// What waits for `session`'s next hook. Claude Code and agy take it in
    /// the hook's reply; Codex is pushed through its app-server instead.
    fn hook_items(
        &self,
        session: &Session,
        committee: &CommitteeId,
    ) -> Result<Vec<QueueItem>, IpcError> {
        if !matches!(session.runtime, Runtime::Claude | Runtime::Agy) {
            return Ok(Vec::new());
        }
        let sid = session.session_id.as_str();
        let agent = &session.agent;
        let mut items = self.store.queued_for(sid).map_err(internal)?;
        let live = self.checked_live_sessions().map_err(internal)?;
        let cands = routing::candidates(&live, agent, committee);
        for item in self.store.pending_for(agent, committee).map_err(internal)? {
            if let Route::To(s) = self.route(&item, &cands).map_err(internal)?
                && s.session_id == sid
            {
                items.push(item);
            }
        }
        items.sort_by_key(QueueItem::key);
        items.dedup_by_key(|i| i.key());
        Ok(items)
    }

    /// How many messages wait for `session_id`'s next hook.
    async fn on_waiting(&self, session_id: &str) -> Result<crate::ipc::WaitingReply, IpcError> {
        let stopped_at = chrono::Utc::now().timestamp_millis();
        let turn = lock(&self.working_sessions).get(session_id).copied();
        let session = self.store.session(session_id).map_err(internal)?;
        // Asked by the Stop hook: the turn ended, so no dialog waits.
        if let Err(error) = self.on_claude_turn_end(session_id).await {
            tracing::warn!(%error, session_id, "settling hosted approvals at turn end");
        }
        let mut waiting = 0;
        let mut unanswered = Vec::new();
        if let Some(session) = &session
            && session.is_live()
            && let Some(committee) = session.committee()
        {
            if session.runtime == Runtime::Agy {
                waiting = self.hook_items(session, committee)?.len();
            }
            if waiting == 0
                && self
                    .store
                    .session_host(session_id)
                    .map_err(internal)?
                    .is_some()
            {
                let mut checked = Vec::new();
                for item in self
                    .store
                    .delivered_relays(session_id, committee, true)
                    .map_err(internal)?
                {
                    let root = item.event;
                    let (_, events) = self.thread_events(committee, root.clone()).await?;
                    let handled = events.iter().any(|e| relay_handled(e, &session.agent));
                    checked.push((root, handled));
                }
                for (root, handled) in checked {
                    if self
                        .store
                        .mark_relay_reminded(session_id, &root)
                        .map_err(internal)?
                        && !handled
                    {
                        unanswered.push(root.seq);
                    }
                }
            }
        }
        if waiting == 0
            && unanswered.is_empty()
            && let Some(session) = &session
        {
            let mut working = lock(&self.working_sessions);
            if working.get(session_id).copied() == turn {
                self.store
                    .observe_hook(session, Hook::Stopped, stopped_at)
                    .map_err(internal)?;
                working.remove(session_id);
                let watch = self.watch.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(evidence::DONE_DEBOUNCE as u64)).await;
                    let _ = watch.send(WatchEvent::Sessions);
                });
                self.publish(WatchEvent::Sessions);
            }
        }
        Ok(crate::ipc::WaitingReply {
            waiting,
            unanswered,
        })
    }

    async fn hook_context(
        &self,
        session: &Session,
        event: HookEvent,
        brief: Option<&Brief>,
        chair: Option<&SenatorName>,
        reserved: usize,
    ) -> Result<(Option<String>, usize), IpcError> {
        let Some(committee) = session.committee().cloned() else {
            return Ok((None, 0));
        };
        let sid = session.session_id.as_str();
        let agent = &session.agent;
        let hosted_start = event == HookEvent::SessionStart
            && self.store.session_host(sid).map_err(internal)?.is_some();
        let items = if hosted_start {
            Vec::new()
        } else {
            self.hook_items(session, &committee)?
        };

        let mut parts = Vec::new();
        let mut budget = HOOK_CONTEXT_MAX.saturating_sub(reserved);
        if event == HookEvent::SessionStart {
            let line = orientation(
                &committee,
                agent,
                self.senate_path().as_ref(),
                chair,
                brief.is_some_and(|b| !b.groups.is_empty()),
                self.locale,
            );
            budget = budget.saturating_sub(format::char_len(&line) + 2);
            parts.push(line);
        }
        // A brief_chars near the hook's cap still leaves the backlog room.
        let reserve = if items.is_empty() {
            0
        } else {
            HOOK_BACKLOG_RESERVE
        };
        let room = self.config.brief_chars.min(budget.saturating_sub(reserve));
        if let Some(text) = brief.and_then(|b| brief_context(b, room, self.locale)) {
            budget = budget.saturating_sub(format::char_len(&text) + 2);
            parts.push(text);
        }
        let mut delivered = 0;
        if !items.is_empty() {
            self.watch_claude_handoff(session).await;
            let dropped = self.store.dropped(agent, &committee).map_err(internal)?;
            let resent: Vec<ItemKey> = items
                .iter()
                .filter(|i| &i.agent == agent && i.redelivered)
                .map(QueueItem::key)
                .collect();
            let events: Vec<Event> = items
                .into_iter()
                .filter(|i| &i.agent == agent)
                .map(|i| self.annotate(agent, i.event))
                .collect();
            // Sized with the note when anything offered was re-sent, so the
            // batch still fits once it is said.
            let fit = format::render_push_noting(
                &events,
                &self.reader(agent),
                budget,
                0,
                format::PushNotes {
                    dropped,
                    redelivered: !resent.is_empty(),
                },
                self.locale,
            )
            .included;
            let keys = keys_of(agent, &events[..fit]);
            let claimed = self
                .store
                .claim_for_hook(&keys, sid, session.incarnation)
                .map_err(internal)?;
            self.observe_routes(
                &claimed,
                senate_observe_protocol::RoutePhase::Delivered,
                None,
            );
            let mine: Vec<Event> = events
                .iter()
                .filter(|e| claimed.contains(&(agent.clone(), e.committee.clone(), e.seq)))
                .cloned()
                .collect();
            if !mine.is_empty() {
                self.own_roots(agent, &mine, sid).map_err(internal)?;
                let notes = format::PushNotes {
                    dropped,
                    redelivered: claimed.iter().any(|k| resent.contains(k)),
                };
                let rendered = format::render_push_noting(
                    &mine,
                    &self.reader(agent),
                    budget,
                    events.len() - fit,
                    notes,
                    self.locale,
                );
                parts.push(rendered.text);
                delivered = mine.len();
                self.store
                    .consume_dropped(agent, &committee, dropped)
                    .map_err(internal)?;
            }
        }
        let text = parts.join("\n\n");
        Ok(((!text.is_empty()).then_some(text), delivered))
    }

    async fn on_session_end(
        self: &Arc<Self>,
        session_id: &str,
        host_id: Option<&EventId>,
    ) -> Result<serde_json::Value, IpcError> {
        let began = Instant::now();
        // A child that never published must not touch a prior session row.
        if self.hosts.unpublished(session_id) {
            return Ok(serde_json::json!({}));
        }
        let _binding = self.session_bindings.write().await;
        let current = match host_id {
            Some(id) => match self.store.session_for_host(id).map_err(internal)? {
                Some(current) => current,
                None => return Ok(serde_json::json!({})),
            },
            None => session_id.to_string(),
        };
        let session_id = current.as_str();
        if Runtime::Acp.native_id(session_id).is_some() {
            // Its process answered nothing more once it ended.
            self.relay.drop_session(session_id);
        }
        let paths = Paths::new(&self.home);
        let registered = self.store.session_host(session_id).map_err(internal)?;
        if let Some(id) = host_id
            && registered.as_ref() == Some(id)
            && crate::host::shares_codex_thread(&paths, id)
        {
            self.store
                .clear_session_host(session_id, id)
                .map_err(internal)?;
            return Ok(serde_json::json!({}));
        }
        match (host_id, registered.as_ref()) {
            (Some(expected), actual) if Some(expected) != actual => {
                return Ok(serde_json::json!({}));
            }
            (None, Some(id)) if crate::host::running(&paths, id).map_err(IpcError::internal)? => {
                crate::host::clear_shared_codex_thread(&paths, id).map_err(IpcError::internal)?;
                self.on_host_hook_processed(id, began);
                return Ok(serde_json::json!({}));
            }
            _ => {}
        }
        self.no_longer_working(session_id);
        let before = self.store.session(session_id).map_err(internal)?;
        if self
            .store
            .set_session_state(session_id, SessionState::Ended)
            .map_err(internal)?
        {
            // What the session opened for itself goes with it.
            self.close_terminals_of(session_id);
            if let Some(session) = &before
                && let Err(error) = self.remember_history_name(session)
            {
                tracing::warn!(%error, "recording the ended session's display name");
            }
            self.committees_changed.notify_one();
            self.work.notify_one();
            // The hook waits for this reply; the checkpoint does not keep it.
            if let Some(session) = before.filter(|s| {
                s.committee().is_some() && (registered.is_none() || s.joined_committee.is_some())
            }) {
                let shared = self.clone();
                tokio::spawn(async move {
                    shared
                        .auto_checkpoint(&session, CheckpointTrigger::SessionEnd)
                        .await;
                });
            }
        }
        Ok(serde_json::json!({}))
    }

    // ---- checkpoints -------------------------------------------------------

    /// Refresh the session's branch and binding without running the branch
    /// file-copy workflow from the daemon's checkpoint path.
    async fn follow_branch(&self, session: &Session, root: &Path) -> Result<Session, IpcError> {
        let branch = checkpoint::branch(root).await;
        let directory =
            crate::safe_path::Directory::open(root).and_then(|dir| dir.child(".senate", false));
        let committee_file = match directory {
            Ok(dir) => {
                match dir.read(crate::follow::MARKER, 4096) {
                    Ok(bytes)
                        if crate::follow::checkpoint_marker_matches(&bytes, branch.as_deref()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    _ => {
                        return Err(IpcError::bad_request(
                            "The .senate files are out of step with this branch. Run senate where in the worktree before checkpointing.",
                        ));
                    }
                }
                dir.read("committee", 4096)
                    .ok()
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(IpcError::bad_request(format!(
                    "Cannot open the worktree .senate directory: {error}"
                )));
            }
        };
        let inferred = session::infer_committee(
            branch.as_deref(),
            committee_file.as_deref(),
            self.convention.as_ref(),
        );
        let known = session
            .inferred_committee
            .clone()
            .zip(session.committee_source);
        if branch == session.branch && inferred == known {
            return Ok(session.clone());
        }
        if let Err(e) =
            self.store
                .set_inferred(&session.session_id, branch.as_deref(), inferred.as_ref())
        {
            tracing::warn!("recording the session's branch: {e}");
            return Ok(session.clone());
        }
        if branch != session.branch && session.joined_committee.is_none() {
            lock(&self.rebinds).insert(
                session.session_id.clone(),
                (branch.clone(), inferred.as_ref().map(|(c, _)| c.clone())),
            );
        }
        self.committees_changed.notify_one();
        Ok(self
            .store
            .session(&session.session_id)
            .ok()
            .flatten()
            .unwrap_or_else(|| session.clone()))
    }

    /// Append a snapshot as the session's agent.
    async fn append_checkpoint(
        &self,
        session: &Session,
        committee: CommitteeId,
        payload: &CheckpointPayload,
        summary: Option<String>,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        let body = summary
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_summary(payload));
        let mut event = NewEvent::new(
            committee,
            Kind::Checkpoint,
            Address::senator(&session.agent),
            body,
        )
        .with_refs(Refs {
            commit: Some(payload.commit.clone()),
            path: None,
            branch: Some(payload.branch.clone()),
        })
        .with_meta(meta::CHECKPOINT, payload.value());
        if let Some(id) = id {
            event = event.with_id(id);
        }
        let posted = self.post(event).await?;
        tracing::info!(
            agent = %session.agent,
            committee = %posted.committee,
            seq = %posted.seq,
            trigger = payload.trigger.as_str(),
            at = %payload.at(),
            "checkpoint"
        );
        Ok(posted)
    }

    async fn on_checkpoint(
        &self,
        selector: &SessionSelector,
        summary: Option<String>,
        mut files: CheckpointFiles,
        push: bool,
        id: Option<EventId>,
    ) -> Result<CheckpointReply, IpcError> {
        let session = self.resolve(selector)?;
        let Some(root) = self.checkpoint_cwd(&session) else {
            return Err(IpcError::bad_request(format!(
                "{} is not in a git worktree; a checkpoint records a branch and a commit",
                session.cwd.display()
            )));
        };
        let session = self.follow_branch(&session, &root).await?;
        let committee = self.bound(&session)?;
        for text in [&mut files.progress, &mut files.decisions, &mut files.open]
            .into_iter()
            .flatten()
        {
            if !text.ends_with('\n') {
                text.push('\n');
            }
        }
        let written = checkpoint::write_files(&root, &files).map_err(|e| {
            IpcError::internal(format!(
                "writing the checkpoint files under {}: {e}",
                root.display()
            ))
        })?;
        let trigger = if push {
            CheckpointTrigger::Handoff
        } else {
            CheckpointTrigger::Tool
        };
        let (payload, truncated) = checkpoint::snapshot(
            &root,
            trigger,
            session.transcript_path.as_deref(),
            Some(files),
        )
        .await
        .map_err(IpcError::bad_request)?;
        let posted = self
            .append_checkpoint(&session, committee, &payload, summary, id)
            .await?;
        if let Some(entry) = lock(&self.auto).get_mut(&(session.agent.clone(), root.clone())) {
            entry.head.clone_from(&payload.commit);
            entry.branch.clone_from(&session.branch);
            entry.last = Instant::now();
        }
        lock(&self.tool_checkpoints).insert(session.agent.clone(), (Instant::now(), posted.seq));
        let present = [
            (&payload.files.progress, PROGRESS_FILE),
            (&payload.files.decisions, DECISIONS_FILE),
            (&payload.files.open, OPEN_FILE),
        ]
        .into_iter()
        .filter(|(f, _)| f.is_some())
        .map(|(_, name)| name.to_string())
        .collect();
        Ok(CheckpointReply {
            posted,
            branch: payload.branch,
            commit: payload.commit,
            pushed: payload.pushed,
            written: written.into_iter().map(str::to_string).collect(),
            files: present,
            truncated,
            push_output: None,
            push_error: push.then(|| "Run the handoff through the session's MCP checkpoint tool to push from its process scope".into()),
        })
    }

    /// An automatic checkpoint (see the module docs): never pushes, and is
    /// skipped when the log's latest one of the session's agent already says
    /// the same. Another agent's checkpoint does not count.
    async fn auto_checkpoint(&self, session: &Session, trigger: CheckpointTrigger) {
        let Some(root) = self.checkpoint_cwd(session) else {
            return;
        };
        let Ok(session) = self.follow_branch(session, &root).await else {
            return;
        };
        let session = &session;
        let Some(committee) = session.committee().cloned() else {
            return;
        };
        if trigger == CheckpointTrigger::SessionEnd
            && self.seat_is_unseated(&committee, &session.agent).await != Ok(false)
        {
            return;
        }
        let Ok((payload, _)) =
            checkpoint::snapshot(&root, trigger, session.transcript_path.as_deref(), None).await
        else {
            return;
        };
        match self.api.latest_checkpoint(&committee, &session.agent).await {
            Ok(Some(latest))
                if latest.checkpoint.commit == payload.commit
                    && latest.checkpoint.branch == payload.branch
                    && latest.checkpoint.pushed == payload.pushed
                    && latest.checkpoint.files == payload.files =>
            {
                tracing::debug!(%committee, trigger = trigger.as_str(), "checkpoint unchanged; skipped");
                return;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::debug!(%committee, "no automatic checkpoint: the latest is unknown ({e})");
                return;
            }
        }
        if let Err(e) = self
            .append_checkpoint(session, committee.clone(), &payload, None, None)
            .await
        {
            tracing::warn!(%committee, trigger = trigger.as_str(), "automatic checkpoint failed: {e}");
        }
    }

    /// Poll each live bound worktree for a commit or branch change, or an
    /// elapsed checkpoint interval.
    async fn poll_checkpoints(&self) {
        let sessions = match self.checked_live_sessions() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("reading sessions for checkpoints: {e}");
                return;
            }
        };
        let mut seen = BTreeSet::new();
        for session in sessions.iter().filter(|s| s.committee().is_some()) {
            let Some(root) = self.checkpoint_cwd(session) else {
                continue;
            };
            let key = (session.agent.clone(), root.clone());
            if !seen.insert(key.clone()) {
                continue;
            }
            let Ok(refreshed) = self.follow_branch(session, &root).await else {
                continue;
            };
            let session = &refreshed;
            if session.committee().is_none() {
                continue;
            }
            let Some(head) = checkpoint::head(&root).await else {
                continue;
            };
            let trigger = {
                let mut auto = lock(&self.auto);
                let entry = auto.entry(key.clone()).or_insert_with(|| AutoCheckpoint {
                    head: head.clone(),
                    branch: session.branch.clone(),
                    last: Instant::now(),
                });
                if entry.head != head || entry.branch != session.branch {
                    entry.head.clone_from(&head);
                    entry.branch.clone_from(&session.branch);
                    Some(CheckpointTrigger::Commit)
                } else if entry.last.elapsed() >= self.timing.checkpoint_interval {
                    Some(CheckpointTrigger::Interval)
                } else {
                    None
                }
            };
            if let Some(trigger) = trigger {
                self.auto_checkpoint(session, trigger).await;
                if let Some(entry) = lock(&self.auto).get_mut(&key) {
                    entry.last = Instant::now();
                }
            }
        }
        lock(&self.auto).retain(|key, _| seen.contains(key));
    }

    fn resolve(&self, selector: &SessionSelector) -> Result<Session, IpcError> {
        self.resolve_with_activity(selector, true)
    }

    fn resolve_with_activity(
        &self,
        selector: &SessionSelector,
        touch: bool,
    ) -> Result<Session, IpcError> {
        if let Some(companion) = self.companion_session(selector) {
            return Ok(companion);
        }
        let mut sessions = self.store.sessions().map_err(internal)?;
        sessions.retain(|session| !self.hosts.unpublished(&session.session_id));
        let below = match selector.claude_pid {
            Some(pid) => self.store.sessions_below(pid).map_err(internal)?,
            None => Vec::new(),
        };
        let by_id = selector
            .session_id
            .as_ref()
            .and_then(|id| sessions.iter().find(|s| &s.session_id == id));
        // `sessions()` is most recent first, so `find` picks the latest: the
        // pid a hook reported as Claude's, else a pid above a hook.
        let by_pid = || {
            let pid = selector.claude_pid?;
            sessions
                .iter()
                .filter(|s| s.runtime == Runtime::Claude)
                .find(|s| s.claude_pid == Some(pid))
                .or_else(|| {
                    sessions
                        .iter()
                        .find(|s| s.runtime == Runtime::Claude && below.contains(&s.session_id))
                })
        };
        let Some(session) = by_id.or_else(by_pid) else {
            return Err(IpcError::new(
                codes::NO_SESSION,
                self.locale.pick(
                    "这个会话还没有在 Senate bridge 登记。bridge 通过会话的 SessionStart / \
                     UserPromptSubmit 钩子知道它：确认已运行过 `senate setup install` 且 daemon \
                     在运行，在这个会话里随便发一条消息，然后再试。",
                    "This session is not registered with the Senate bridge. The bridge learns \
                     about a session from its SessionStart / UserPromptSubmit hooks: make sure \
                     `senate setup install` was run and the daemon is up, send any prompt in this \
                     session, then try again.",
                ),
            ));
        };
        if touch {
            self.store
                .touch_session(&session.session_id)
                .map_err(internal)?;
        }
        Ok(session.clone())
    }

    fn bound(&self, session: &Session) -> Result<CommitteeId, IpcError> {
        session.committee().cloned().ok_or_else(|| {
            // The branch convention is a way to bind only when it is on.
            let branch = self.convention.as_ref().map(|naming| {
                naming
                    .developer(
                        &CommitteeId::new("committee")
                            .unwrap_or_else(|_| unreachable!("a valid id")),
                        &self.config.person,
                    )
                    .replace("/committee/", "/<committee>/")
            });
            IpcError::new(
                codes::NOT_JOINED,
                match self.locale {
                    Locale::Zh => format!(
                        "这个会话没有加入任何 Senate 委员会。请你的用户在这个工作区里运行 \
                         `senate join <committee>`（写入 `.senate/committee`）{}，\
                         或者调用 join(committee) 只为这个会话加入。",
                        branch
                            .map(|b| format!("，或者改在 `{b}` 分支上工作"))
                            .unwrap_or_default()
                    ),
                    Locale::En => format!(
                        "This session is not joined to a Senate committee. Ask your user to run \
                         `senate join <committee>` in this worktree (it writes \
                         `.senate/committee`){}, or call join(committee) to join for this \
                         session only.",
                        branch
                            .map(|b| format!(", or to work on a `{b}` branch"))
                            .unwrap_or_default()
                    ),
                },
            )
        })
    }

    /// Append, turning the server's `ambiguous_recipient` into an error that
    /// carries the candidates and tells the asker how to choose.
    async fn post(&self, event: NewEvent) -> Result<Posted, IpcError> {
        self.post_receipt(event).await.map(|(posted, _)| posted)
    }

    async fn post_receipt(
        &self,
        event: NewEvent,
    ) -> Result<(Posted, Option<senate_core::joint::JointProvenance>), IpcError> {
        approval_guard::check_person_author(
            event.from == self.person() || self.people().is_person_address(&event.from),
        )?;
        let event = if self.api.uses_local_transport() {
            approval_guard::annotate_origin(event)
        } else {
            event
        };
        let r = match self.api.append(&event).await {
            Ok(r) => r,
            Err(e) => {
                if let Some(candidates) = e.ambiguous_candidates() {
                    return Err(IpcError::ambiguous(
                        ambiguous_message(candidates, self.locale),
                        candidates.to_vec(),
                    ));
                }
                return Err(server_error(e));
            }
        };
        if !r.duplicate {
            // An agent that writes in a thread has acted on what it was
            // handed there.
            self.note_acted(&r.event);
            self.observe_route(
                &r.event.committee,
                r.event.seq,
                None,
                senate_observe_protocol::RoutePhase::Received,
                None,
            );
            self.observe_route(
                &r.event.committee,
                r.event.seq,
                None,
                senate_observe_protocol::RoutePhase::Filed,
                None,
            );
        }
        let joint = senate_core::joint::JointProvenance::of(&r.event);
        Ok((
            Posted {
                intended: senate_core::locator::intended(&r.event),
                notes: self.recipient_notes(&r.event).await,
                committee: r.event.committee,
                seq: r.event.seq,
                to: r.event.to,
                thread: r.event.thread,
                duplicate: r.duplicate,
                unseen_escalation: None,
            },
            joint,
        ))
    }

    /// The agents a message just sent is for that have no session open, so
    /// its receipt says that it waits ([`RecipientNote`]). Here those are
    /// the agents it is addressed to and the chair, when it is to `chair`;
    /// on another committee, the seat a cross-committee discussion is with.
    /// A person is left out: they read when they read. Best effort: when
    /// the server does not say in time, the receipt says nothing.
    async fn recipient_notes(&self, event: &Event) -> Vec<RecipientNote> {
        if !matches!(
            event.kind,
            Kind::Question | Kind::Request | Kind::Answer | Kind::Note
        ) {
            return Vec::new();
        }
        let mut seats: Vec<(CommitteeId, SenatorName, Locator)> = Vec::new();
        for address in &event.to {
            let agent = match address {
                Address::Chair => self.current_chair(&event.committee).await,
                other => self.people().as_agent(other).cloned(),
            };
            if let Some(agent) = agent {
                let who = Locator::from(Address::senator(&agent));
                seats.push((event.committee.clone(), agent, who));
            }
        }
        // A cross-committee discussion's first message names the chair it
        // was pinned to; a reply in one, the seat it went to. Anything
        // else meant for a seat elsewhere is on the Speaker's desk, not
        // waiting on that seat.
        let peer = event
            .is_chair_discussion()
            .then(|| {
                event
                    .meta
                    .get(meta::CHAIR_DISCUSSION)
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<Locator>().ok())
                    .or_else(|| senate_core::locator::intended(event))
            })
            .flatten();
        if let Some(peer) = peer
            && let (Some(committee), Some(agent)) = (peer.committee(), peer.address().as_senator())
        {
            seats.push((committee.clone(), agent.clone(), peer.clone()));
        }
        let mut notes = Vec::new();
        let mut pages: HashMap<CommitteeId, Option<api::PresencePage>> = HashMap::new();
        for (committee, agent, who) in seats {
            if !pages.contains_key(&committee) {
                let page =
                    tokio::time::timeout(RECIPIENT_NOTE_TIMEOUT, self.api.presence(&committee))
                        .await
                        .ok()
                        .and_then(Result::ok);
                pages.insert(committee.clone(), page);
            }
            let Some(Some(page)) = pages.get(&committee) else {
                continue;
            };
            // Only what the server knows: a seat it has no presence for
            // is not claimed to be away. Every state but online is one
            // without a session: taken over (the Speaker may answer for it
            // within moments of the question) and reassigned too.
            let Some(presence) = page.agents.iter().find(|p| p.agent == agent) else {
                continue;
            };
            let away = presence.state != senate_core::PresenceState::Online;
            if away && !notes.iter().any(|n: &RecipientNote| n.who == who) {
                notes.push(RecipientNote {
                    who,
                    away: true,
                    last_seen: presence.last_seen,
                    paused: presence.paused,
                    chair_now: None,
                });
            }
        }
        notes
    }

    async fn on_ask(
        &self,
        selector: &SessionSelector,
        to: Vec<Address>,
        body: String,
        refs: Option<Refs>,
        id: Option<EventId>,
        request: bool,
    ) -> Result<Posted, IpcError> {
        let session = self.resolve(selector)?;
        let committee = self.bound(&session)?;
        routing::check_ask_recipients(&to, &self.people(), self.locale)
            .map_err(IpcError::bad_request)?;
        let me = Address::senator(&session.agent);
        if to.contains(&me) {
            return Err(IpcError::bad_request(match self.locale {
                Locale::Zh => format!("{} 就是这个会话自己；请问队友的 agent", me.in_text()),
                Locale::En => format!(
                    "{} is this session's own agent; ask a teammate's agent instead",
                    me.in_text()
                ),
            }));
        }
        if body.trim().is_empty() {
            return Err(IpcError::bad_request("`body` is empty"));
        }
        let mut to = to;
        self.check_senators(&mut to, &committee).await?;
        let mut refs = refs.unwrap_or_default();
        if refs.branch.is_none() {
            refs.branch = session.branch.clone();
        }
        let kind = if request {
            Kind::Request
        } else {
            Kind::Question
        };
        let mut event = NewEvent::new(committee, kind, me, body)
            .with_to(to)
            .with_refs(refs);
        if let Some(id) = id {
            event = event.with_id(id);
        }
        self.post(event).await
    }

    /// An API error from a page read, after noting the epoch it names.
    async fn page_error(&self, e: ApiClientError) -> IpcError {
        self.note_epoch(e.epoch()).await;
        server_error(e)
    }

    /// Inspect the log and queue without performing intake, resetting an epoch,
    /// touching a session, or advancing either kind of read cursor.
    async fn receipt(
        &self,
        committee: &CommitteeId,
        seq: Seq,
    ) -> Result<ipc::EventReceipt, IpcError> {
        let missing = || {
            IpcError::bad_request(match self.locale {
                Locale::Zh => format!("{committee} 没有 seq {seq} 的事件。"),
                Locale::En => format!("No event recorded at seq {seq} on {committee}."),
            })
        };
        let before = seq.0.checked_sub(1).ok_or_else(missing)?;
        let page = match self.api.events(committee, Seq(before), Some(1)).await {
            Ok(page) => page,
            Err(e) if e.is_cursor_ahead() => return Err(missing()),
            Err(e) => return Err(server_error(e)),
        };
        let value = page.events.into_iter().next().ok_or_else(missing)?;
        let event = match client::decode_event(value) {
            Decoded::Event(e) if e.seq == seq => e,
            Decoded::Undecodable { error, .. } => return Err(IpcError::bad_request(error)),
            _ => return Err(missing()),
        };
        let local_deliveries = self.store.local_deliveries(&event).map_err(internal)?;
        Ok(ipc::EventReceipt {
            committee: event.committee,
            seq,
            id: event.id,
            thread: event.thread.unwrap_or(seq),
            kind: event.kind,
            from: event.from,
            to: event.to,
            local_deliveries,
        })
    }

    /// One stored event, read as `GET .../events?after=<seq-1>&limit=1`.
    async fn fetch_event(&self, committee: &CommitteeId, seq: Seq) -> Result<Event, IpcError> {
        let not_found =
            || IpcError::bad_request(format!("there is no event with seq {seq} in {committee}"));
        let Some(before) = seq.0.checked_sub(1) else {
            return Err(not_found());
        };
        let page = match self.api.events(committee, Seq(before), Some(1)).await {
            Ok(page) => page,
            // `seq - 1` is beyond the head: there is no such event.
            Err(e) if e.is_cursor_ahead() => {
                self.note_epoch(e.epoch()).await;
                return Err(not_found());
            }
            Err(e) => return Err(self.page_error(e).await),
        };
        self.note_epoch(page.epoch.as_deref()).await;
        let Some(value) = page.events.into_iter().next() else {
            return Err(not_found());
        };
        match client::decode_event(value) {
            Decoded::Event(e) if e.seq == seq => Ok(*e),
            Decoded::Undecodable {
                seq: Some(found),
                error,
            } if found == seq => Err(IpcError::bad_request(format!(
                "event {seq} in {committee} cannot be read by this bridge ({error})"
            ))),
            _ => Err(not_found()),
        }
    }

    /// The session a request names, if any, and the committee it acts on:
    /// `committee` when given (then no session is needed: the desktop app has
    /// none), else the session's bound one.
    fn session_and_committee(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
    ) -> Result<(Option<Session>, CommitteeId), IpcError> {
        match committee {
            Some(committee) => {
                let session = if selector.session_id.is_some() {
                    Some(self.resolve(selector)?)
                } else if selector.claude_pid.is_some() {
                    self.resolve(selector).ok()
                } else {
                    None
                };
                Ok((session, committee))
            }
            None => {
                let session = self.resolve(selector)?;
                let committee = self.bound(&session)?;
                Ok((Some(session), committee))
            }
        }
    }

    /// Who speaks in a request that may come without a session: the
    /// person (`as_person`), else the session's agent, else the agent the
    /// request names or the only one on the committee
    /// ([`Shared::agent_without_session`]).
    fn speaker_for(
        &self,
        session: Option<&Session>,
        committee: &CommitteeId,
        acting: &Acting,
    ) -> Result<Address, IpcError> {
        if acting.as_person {
            return Ok(self.person());
        }
        let agent = match session {
            Some(s) => s.agent.clone(),
            None => self.agent_without_session(committee, acting.agent.as_ref())?,
        };
        Ok(Address::senator(&agent))
    }

    async fn on_answer(
        &self,
        selector: &SessionSelector,
        thread: Seq,
        body: String,
        id: Option<EventId>,
        acting: Acting,
    ) -> Result<Posted, IpcError> {
        let (session, committee) =
            self.session_and_committee(selector, acting.committee.clone())?;
        if body.trim().is_empty() {
            return Err(IpcError::bad_request("`body` is empty"));
        }
        let root = self.task_root(&committee, thread).await?;
        let thread = root.seq;
        let asker = root
            .on_behalf_of
            .clone()
            .unwrap_or_else(|| root.from.clone());
        let companion = session.as_ref().is_some_and(Self::is_companion);
        if companion && acting.as_person {
            return Err(IpcError::bad_request(
                "a companion session answers as the agent",
            ));
        }
        if companion
            && lock(&self.companion)
                .as_ref()
                .is_some_and(|c| c.root != thread)
        {
            return Err(IpcError::bad_request(
                "a companion session answers only the question it was started for",
            ));
        }
        let from = self.speaker_for(session.as_ref(), &committee, &acting)?;
        // A discussion opened here with another committee's chair stays
        // with whoever chaired it then: which committee that is.
        let opened_with_chair_of = (root.is_chair_discussion() && root.from == from)
            .then(|| senate_core::locator::intended(&root))
            .flatten()
            .filter(|target| target.address() == &Address::Chair)
            .and_then(|target| target.committee().cloned());
        let seen = self.seen_before(&committee, &[thread])?;
        let to = if companion || from != asker {
            let mut to = vec![asker];
            // A person's reply also answers whoever put the thread to them
            // and is waiting on their word: the escalation in force, when
            // they had seen it (one written before it does not end it).
            if acting.as_person
                && let Some(by) = self
                    .escalated_to_person_by(&committee, &root, seen_in(&seen, thread))
                    .await?
                && !to.contains(&by)
            {
                to.push(by);
            }
            to
        } else if root.is_chair_discussion() && root.from == from {
            // A discussion started here has a server-pinned peer on the
            // other committee and no local recipient.
            Vec::new()
        } else {
            let (_, events) = self.thread_events(&committee, root).await?;
            let mut to = self.thread_participants(&events, &from, false);
            if acting.as_person
                && let Some(root_event) = events.first()
                && let Some(by) = self
                    .escalated_to_person_by(&committee, root_event, seen_in(&seen, thread))
                    .await?
                && !to.contains(&by)
            {
                to.push(by);
            }
            if to.contains(&Address::Chair)
                && self.current_chair(&committee).await.as_ref() == from.as_senator()
            {
                to.retain(|address| *address != Address::Chair);
            }
            if to.contains(&Address::Speaker) && self.desk_pusher().as_ref() == from.as_senator() {
                to.retain(|address| *address != Address::Speaker);
            }
            if to.is_empty() {
                return Err(IpcError::bad_request(self.locale.pick(
                    format!(
                        "委员会 `{committee}` 的 thread {thread} 中没有其他参与者可以接收回复。"
                    ),
                    format!(
                        "There is nobody else to reply to in thread {thread} on `{committee}`."
                    ),
                )));
            }
            to
        };
        // The companion is a secretary of the agent: its answer is the
        // agent's, given by its secretary.
        let (from, behalf) = match (companion, from) {
            (true, principal) => (
                Address::senator(&self.companion_config.name),
                Some(principal),
            ),
            (false, from) => (from, None),
        };
        let mut event = NewEvent::new(committee, Kind::Answer, from, body)
            .with_to(to)
            .in_thread(thread);
        if acting.as_person {
            event = event.with_meta(meta::SEEN, serde_json::json!(seen_in(&seen, thread).0));
        }
        if let Some(principal) = behalf {
            // Registered before it speaks for the agent: the server takes
            // an answer on an agent's behalf only from its secretary.
            if let Address::Senator(agent) = &principal {
                lock(&self.companion_registered).remove(agent);
                self.register_companion(agent).await;
            }
            event = event
                .on_behalf_of(principal)
                .with_meta(meta::TAKEOVER, serde_json::json!(true));
        }
        if let Some(id) = id {
            event = event.with_id(id);
        }
        let mut posted = self.post(event).await?;
        if let Some(there) = opened_with_chair_of {
            self.note_chair_changed(&mut posted, &there).await;
        }
        if companion && let Some(c) = lock(&self.companion).as_mut() {
            c.answered = true;
        }
        if acting.as_person {
            posted.unseen_escalation = self.mark_after_speaking(&posted, &[thread], &seen).await?;
        }
        Ok(posted)
    }

    /// The agent whose escalation to this bridge's person is in force on
    /// the thread of `root`, when the person has seen it (`seen` at or
    /// above it): their reply is the word that agent waits on. `None` when
    /// nothing is escalated to them, it came from the Speaker or a person,
    /// or the reply crossed it.
    async fn escalated_to_person_by(
        &self,
        committee: &CommitteeId,
        root: &Event,
        seen: Seq,
    ) -> Result<Option<Address>, IpcError> {
        let (_, mut events) = self.thread_events(committee, root.clone()).await?;
        events.sort_by_key(|e| e.seq);
        let people = self.people();
        let mut board = senate_core::TaskBoard::new(people.clone());
        for event in &events {
            board.observe(event);
        }
        let Some(escalation) = board.get(root.seq).and_then(|t| t.escalation.as_ref()) else {
            return Ok(None);
        };
        if escalation.to != self.config.person || escalation.seq > seen {
            return Ok(None);
        }
        Ok(people
            .as_agent(&escalation.by)
            .map(|_| escalation.by.clone()))
    }

    /// A reply in a discussion opened with the chair of `there` went to the
    /// senator who chaired it when it began. When someone else chairs it
    /// now, the receipt says so ([`RecipientNote::chair_now`]): the reply
    /// is delivered as before, and the sender knows to ask the chair
    /// afresh. Best effort, like the rest of the notes.
    async fn note_chair_changed(&self, posted: &mut Posted, there: &CommitteeId) {
        let Some(peer) = posted.intended.clone() else {
            return;
        };
        let Some(then) = peer.address().as_senator() else {
            return;
        };
        let chair = tokio::time::timeout(RECIPIENT_NOTE_TIMEOUT, self.api.chair(there))
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|info| info.chair);
        let Some(now) = chair.filter(|now| now != then) else {
            return;
        };
        match posted.notes.iter_mut().find(|note| note.who == peer) {
            Some(note) => note.chair_now = Some(now),
            None => posted.notes.push(RecipientNote {
                who: peer,
                away: false,
                last_seen: None,
                paused: false,
                chair_now: Some(now),
            }),
        }
    }

    /// The root of the thread `thread` is in (a message inside a thread
    /// names its root).
    async fn task_root(&self, committee: &CommitteeId, thread: Seq) -> Result<Event, IpcError> {
        let event = self.fetch_event(committee, thread).await?;
        match event.thread {
            Some(root) if root != event.seq => self.fetch_event(committee, root).await,
            _ => Ok(event),
        }
    }

    fn status_event(
        committee: CommitteeId,
        from: Address,
        root: Seq,
        status: &StatusPayload,
        id: Option<EventId>,
    ) -> NewEvent {
        let event = NewEvent::new(committee, Kind::Status, from, "")
            .in_thread(root)
            .with_meta(meta::STATUS, status.value());
        match id {
            Some(id) => event.with_id(id),
            None => event,
        }
    }

    async fn on_task(
        &self,
        selector: &SessionSelector,
        thread: Seq,
        mut status: StatusPayload,
        id: Option<EventId>,
        acting: Acting,
    ) -> Result<Posted, IpcError> {
        let (session, committee) =
            self.session_and_committee(selector, acting.committee.clone())?;
        if status.takeover.is_some() || status.escalated_to.is_some() {
            return Err(IpcError::bad_request(
                "use escalate to hand a thread to a person; only people take one over",
            ));
        }
        status.check().map_err(IpcError::bad_request)?;
        let root = self.task_root(&committee, thread).await?;
        // The asker archiving its own thread (not addressed to it) does not
        // take it on: it becomes no owner of it.
        let asker_only = session.as_ref().is_some_and(|s| {
            let me = Address::senator(&s.agent);
            !root.to.contains(&me) && (root.from == me || root.on_behalf_of.as_ref() == Some(&me))
        });
        let owner = session
            .as_ref()
            .filter(|_| !acting.as_person && !asker_only)
            .map(|session| {
                status.session = Some(session.session_id.clone());
                TaskOwner {
                    agent: session.agent.clone(),
                    session: session.session_id.clone(),
                }
            });
        let from = self.speaker_for(session.as_ref(), &committee, &acting)?;
        let event = Self::status_event(committee.clone(), from, root.seq, &status, id);
        let posted = self.post(event).await?;
        if let Some(owner) = owner {
            self.store
                .set_owner(&committee, root.seq, &owner)
                .map_err(internal)?;
        }
        Ok(posted)
    }

    /// The session's agent hands a thread on: to `to`, a person, or with
    /// no `to` one step up ([`Shared::escalate_up`]).
    async fn on_escalate(
        &self,
        selector: &SessionSelector,
        thread: Seq,
        to: Option<Name>,
        reason: Option<String>,
        id: Option<EventId>,
    ) -> Result<EscalateReply, IpcError> {
        let session = self.resolve(selector)?;
        let committee = self.bound(&session)?;
        let root = self.task_root(&committee, thread).await?;
        let Some(to) = to else {
            return self
                .escalate_up(&session, committee, &root, reason, id)
                .await;
        };
        // A name is flat: whether it is a person is the Senate's people's
        // to say (once `/v1/me` has named them).
        let known = lock(&self.senate)
            .as_ref()
            .map(|(_, people)| people.handles().any(|h| h == &to));
        if known == Some(false) {
            return Err(IpcError::bad_request(not_a_person(&to, self.locale)));
        }
        self.escalate_to_person(&session, committee, &root, to, reason, id)
            .await
    }

    async fn on_take(
        &self,
        selector: &SessionSelector,
        thread: Seq,
        id: Option<EventId>,
        committee: Option<CommitteeId>,
    ) -> Result<Posted, IpcError> {
        let (_, committee) = self.session_and_committee(selector, committee)?;
        let root = self.task_root(&committee, thread).await?;
        // A person takes a thread over; the takeover is the field, and the
        // log stores no words for it (they are rendered when shown).
        let mut status = StatusPayload::new(senate_core::StatusState::Suspended);
        status.takeover = Some(self.config.person.clone());
        let event = Self::status_event(committee.clone(), self.person(), root.seq, &status, id);
        let posted = self.post(event).await?;
        // The stream brings the same status back; cancelling now closes the
        // gap before it arrives, for every agent of this bridge.
        self.store
            .cancel(None, &committee, root.seq, true, "takeover")
            .map_err(internal)?;
        self.mark_seen_all(&committee, &[root.seq], posted.seq)?;
        Ok(posted)
    }

    /// The events of the thread `seq` is in, root first, in seq order, and
    /// the roots of the threads they are in. Pages the log from the root on
    /// and keeps the thread's own events, and those of a thread the Speaker
    /// relayed it into (`meta.relayed_from`: a question put to the Speaker
    /// to pick an agent is answered in the relay's thread).
    async fn thread_events(
        &self,
        committee: &CommitteeId,
        root: Event,
    ) -> Result<(Vec<Seq>, Vec<Event>), IpcError> {
        let mut roots = vec![root.seq];
        let mut after = root.seq;
        let mut events = vec![root];
        loop {
            let page = match self.api.events(committee, after, Some(api::MAX_PAGE)).await {
                Ok(page) => page,
                Err(e) => return Err(self.page_error(e).await),
            };
            self.note_epoch(page.epoch.as_deref()).await;
            let Some(last) = page.events.iter().filter_map(client::seq_of).max() else {
                break;
            };
            for value in page.events {
                let Decoded::Event(e) = client::decode_event(value) else {
                    continue;
                };
                let relayed = e.thread.is_none()
                    && e.meta
                        .get(meta::RELAYED_FROM)
                        .and_then(serde_json::Value::as_u64)
                        .is_some_and(|from| roots.contains(&Seq(from)));
                if relayed {
                    roots.push(e.seq);
                    events.push(*e);
                } else if e.thread.is_some_and(|t| roots.contains(&t)) {
                    events.push(*e);
                }
            }
            after = last;
            if !page.has_more {
                break;
            }
        }
        Ok((roots, events))
    }

    /// Authors and addressees other than the speaker. A person's implicit
    /// reply includes addressees of earlier replies. An agent following up
    /// its own root includes only root addressees and authors.
    fn thread_participants(
        &self,
        events: &[Event],
        speaker: &Address,
        include_reply_addressees: bool,
    ) -> Vec<Address> {
        let mut out: Vec<Address> = Vec::new();
        for e in events {
            let addressees = if include_reply_addressees || e.thread.is_none() {
                e.to.as_slice()
            } else {
                &[]
            };
            let named = std::iter::once(&e.from)
                .chain(e.on_behalf_of.iter())
                .chain(addressees);
            for a in named {
                let routable = matches!(a, Address::Senator(_))
                    || (!include_reply_addressees
                        && (matches!(
                            a,
                            Address::Chair | Address::Child { .. } | Address::Guest(_)
                        ) || (*a == Address::Speaker && addressees.contains(a))));
                if routable && a != speaker && !out.contains(a) {
                    out.push(a.clone());
                }
            }
        }
        if out.is_empty()
            && events
                .iter()
                .any(|e| e.from == Address::Speaker || e.to.contains(&Address::Speaker))
        {
            out.push(Address::Speaker);
        }
        out
    }

    /// The person speaks, as themself: a question, note or request, in a
    /// thread of their choosing or a new one.
    #[allow(clippy::too_many_arguments)]
    async fn on_say(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        kind: SayKind,
        mut to: Vec<Address>,
        at: Option<Locator>,
        body: String,
        thread: Option<Seq>,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        let (_, mut committee) = self.session_and_committee(selector, committee)?;
        if body.trim().is_empty() {
            return Err(IpcError::bad_request("`body` is empty"));
        }
        // A qualified name is resolved below; a bare one is checked after.
        let bare = at.is_none();
        if let Some(at) = at {
            // A person's message to a seat elsewhere is delivered directly,
            // on the committee the name resolves to.
            if thread.is_some() {
                return Err(IpcError::bad_request(
                    "a reply stays in its thread; a qualified name starts a new one",
                ));
            }
            let (level, there, address) = self.resolve_seat(&at, &committee).await?;
            if level > 0 {
                // A seat in the Senate above: posted there directly, as the
                // person (their token there).
                return self.say_above(there, kind, address, body, id).await;
            }
            committee = there;
            to = vec![address];
        }
        if let Some(bad) = to.iter().find(|a| {
            !matches!(
                a,
                Address::Senator(_) | Address::AnyAgent | Address::Speaker | Address::Chair
            )
        }) {
            return Err(IpcError::bad_request(format!(
                "a person writes to a senator, `senator::*`, `chair` or `speaker`, not {}",
                bad.in_text()
            )));
        }
        if bare {
            self.check_senators(&mut to, &committee).await?;
        }
        let mut spoke_in = Vec::new();
        let thread = match thread {
            Some(seq) => {
                let root = self.task_root(&committee, seq).await?;
                let (roots, events) = self.thread_events(&committee, root).await?;
                if to.is_empty() {
                    to = self.thread_participants(&events, &self.person(), true);
                }
                // Where the agent that took it works: the latest relay's
                // thread when the Speaker relayed it, else its own.
                let last = roots.last().copied();
                spoke_in = roots;
                last
            }
            None => None,
        };
        if to.is_empty() && kind != SayKind::Note {
            return Err(IpcError::bad_request(
                "a question or request needs someone to ask",
            ));
        }
        let seen = self.seen_before(&committee, &spoke_in)?;
        let mut event =
            NewEvent::new(committee, kind.event_kind(), self.person(), body).with_to(to);
        if let Some(root) = thread {
            // What they had been shown of this thread when they spoke: a
            // fact in the log, so an escalation they had not seen is not
            // ended by words written before it.
            event = event
                .in_thread(root)
                .with_meta(meta::SEEN, serde_json::json!(seen_in(&seen, root).0));
        }
        if let Some(id) = id {
            event = event.with_id(id);
        }
        let mut posted = self.post(event).await?;
        posted.unseen_escalation = self.mark_after_speaking(&posted, &spoke_in, &seen).await?;
        Ok(posted)
    }

    /// Each senator named in `to`, written on `committee`, must be one: a
    /// person, a seated agent or an alias (resolved to the agent it stands
    /// for). Otherwise the message would wait for someone who does not
    /// exist (a mistyped name, or a prefix of a session's id); the server's
    /// refusal names the closest senators.
    async fn check_senators(
        &self,
        to: &mut [Address],
        committee: &CommitteeId,
    ) -> Result<(), IpcError> {
        for address in to.iter_mut() {
            if matches!(address, Address::Senator(_)) {
                let (level, there, resolved) = self
                    .resolve_seat(&Locator::here(address.clone()), committee)
                    .await?;
                if level == 0 && &there == committee {
                    *address = resolved;
                }
            }
        }
        Ok(())
    }

    /// Open `committee` on the server when it has no event there yet: one
    /// note from the person, with an id derived from the committee and the
    /// person, so a repeated join never posts it twice.
    async fn on_open_committee(
        &self,
        committee: CommitteeId,
    ) -> Result<ipc::OpenCommitteeReply, IpcError> {
        let me = self.api.me().await.map_err(server_error)?;
        if me.committees.contains(&committee) {
            return Ok(ipc::OpenCommitteeReply { opened: None });
        }
        if me.archived.contains(&committee) {
            return Err(IpcError::bad_request(archived_refusal(
                &committee,
                self.locale,
            )));
        }
        let person = &self.config.person;
        let body = self.locale.pick(
            format!("{person} 开设了委员会 {committee}"),
            format!("{person} opened committee {committee}"),
        );
        let id = EventId::derived(0, &format!("open-committee\0{committee}\0{person}"));
        let event = NewEvent::new(committee, Kind::Note, self.person(), body).with_id(id);
        let posted = self.post(event).await?;
        Ok(ipc::OpenCommitteeReply {
            opened: Some(posted.seq),
        })
    }

    /// `senate committees archive|unarchive`. Archiving is refused while a
    /// hosted session on the committee runs here, naming each and how to
    /// stop it; the server checks who may and that no agent is connected.
    async fn on_archive_committee(
        &self,
        committee: CommitteeId,
        archived: bool,
        id: Option<EventId>,
    ) -> Result<senate_core::api::CommitteeArchiveInfo, IpcError> {
        if archived {
            let running: Vec<String> = self
                .on_sessions(false)
                .await?
                .rows
                .into_iter()
                .filter(|row| row.committee.as_ref() == Some(&committee) && row.is_running())
                .map(|row| row.label())
                .collect();
            if !running.is_empty() {
                let stop = running
                    .iter()
                    .map(|label| format!("`senate session stop {label}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(IpcError::bad_request(self.locale.pick(
                    format!("{committee} 还有在运行的托管会话：{}。先停止它们：{stop}。", running.join(", ")),
                    format!(
                        "{committee} still has hosted sessions running: {}. Stop them first: {stop}.",
                        running.join(", ")
                    ),
                )));
            }
        }
        let request = senate_core::api::SetCommitteeArchive {
            archived,
            id: id.unwrap_or_default(),
        };
        let info = self
            .api
            .set_committee_archive(&committee, &request)
            .await
            .map_err(|error| match error.status() {
                Some(404 | 405) => IpcError::bad_request(self.locale.pick(
                    "这个 Senate 的服务器版本太旧，不支持归档委员会；请先升级它。",
                    "This Senate's server is too old to archive committees; upgrade it first.",
                )),
                _ => self.refusal(error),
            })?;
        self.refresh_me().await;
        Ok(info)
    }

    /// The Senates a qualified name is looked for in, nearest first: the
    /// one served, then the one above when it is a child.
    pub(crate) fn levels(&self) -> Vec<&ApiClient> {
        std::iter::once(&self.api).chain(&self.uplink).collect()
    }

    /// A person's message for a seat in the Senate above: a new root
    /// there, from the person, with their token there.
    async fn say_above(
        &self,
        committee: CommitteeId,
        kind: SayKind,
        to: Address,
        body: String,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        approval_guard::check_person_author(true)?;
        let Some(above) = &self.uplink else {
            return Err(IpcError::internal("no Senate above"));
        };
        let mut event = NewEvent::new(committee, kind.event_kind(), self.person(), body).to(to);
        if let Some(id) = id {
            event = event.with_id(id);
        }
        let r = above.append(&event).await.map_err(server_error)?;
        Ok(Posted {
            intended: None,
            notes: Vec::new(),
            committee: r.event.committee,
            seq: r.event.seq,
            to: r.event.to,
            thread: r.event.thread,
            duplicate: r.duplicate,
            unseen_escalation: None,
        })
    }

    /// Where a qualified name written from `committee` is: which Senate
    /// (0: the one served; 1: the one above), the committee and the
    /// address there. Each Senate answers for itself, nearest first
    /// ([`crate::client::resolve_outward`]): a committee this Senate has
    /// wins over one of the same name above. Refused, in the person's
    /// language, when the name is in none of them, names something that
    /// does not exist, or is ambiguous.
    pub(crate) async fn resolve_seat(
        &self,
        at: &Locator,
        committee: &CommitteeId,
    ) -> Result<(usize, CommitteeId, Address), IpcError> {
        let (level, found) = crate::client::resolve_outward(&self.levels(), at, Some(committee))
            .await
            .map_err(server_error)?;
        match found {
            api::Resolved::Here {
                committee, address, ..
            } => Ok((level, committee, address)),
            api::Resolved::Elsewhere => Err(IpcError::bad_request(match self.locale {
                Locale::Zh => format!(
                    "{} 不在这个 Senate，也不在它知道的任何上一级 Senate 里。",
                    at.in_text()
                ),
                Locale::En => format!(
                    "{} is not in this Senate, nor in any Senate above it knows of.",
                    at.in_text()
                ),
            })),
            api::Resolved::Unknown { reason } => Err(IpcError::bad_request(match self.locale {
                Locale::Zh => format!("{} 无法送达：{reason}", at.in_text()),
                Locale::En => format!("{} cannot be reached: {reason}", at.in_text()),
            })),
            api::Resolved::Ambiguous { candidates } => {
                let list = candidates
                    .iter()
                    .map(Locator::in_text)
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(IpcError::bad_request(match self.locale {
                    Locale::Zh => format!("{} 指向不止一处：{list}。写明其中一个。", at.in_text()),
                    Locale::En => format!(
                        "{} names more than one place: {list}. Name one of them.",
                        at.in_text()
                    ),
                }))
            }
        }
    }

    /// How far the person had seen each of `roots` before they spoke.
    fn seen_before(
        &self,
        committee: &CommitteeId,
        roots: &[Seq],
    ) -> Result<Vec<(Seq, Seq)>, IpcError> {
        Ok(self
            .store
            .seen(committee)
            .map_err(internal)?
            .into_iter()
            .filter(|(root, _)| roots.contains(root))
            .collect())
    }

    /// The person just spoke in `roots`: replying is reading, so they have
    /// seen each thread up to their words, but when an escalation to them
    /// arrived after what they had seen (`before`) that one was never shown:
    /// the thread's mark stays where it was, so it stays new. Returns the earliest such escalation
    /// still in force after their words, for the command to say so.
    ///
    /// When the server cannot say what is in force, nothing is marked: the
    /// person sees a thread again rather than miss an escalation.
    async fn mark_after_speaking(
        &self,
        posted: &Posted,
        roots: &[Seq],
        before: &[(Seq, Seq)],
    ) -> Result<Option<Seq>, IpcError> {
        let board = match self.api.threads(&posted.committee, None).await {
            Ok(page) => page.threads,
            Err(e) => {
                tracing::debug!("could not tell what the reply left unseen: {e}");
                return Ok(None);
            }
        };
        let me = &self.config.person;
        let mut unseen: Option<Seq> = None;
        for root in roots {
            let crossed = board
                .iter()
                .find(|t| t.root == *root)
                .and_then(|t| t.escalation.as_ref())
                .filter(|e| &e.to == me && e.seq > seen_in(before, *root))
                .map(|e| e.seq);
            match crossed {
                // Only what was shown before they spoke counts as seen: the
                // mark is one number, and anything above it that was not
                // shown (the escalation, and what came with it) stays new.
                Some(esc) => unseen = Some(unseen.map_or(esc, |u| u.min(esc))),
                None => self.mark_seen_all(&posted.committee, &[*root], posted.seq)?,
            }
        }
        Ok(unseen)
    }

    /// The person has seen each of `roots` up to `seq`.
    fn mark_seen_all(
        &self,
        committee: &CommitteeId,
        roots: &[Seq],
        seq: Seq,
    ) -> Result<(), IpcError> {
        for root in roots {
            self.store
                .mark_seen(committee, *root, seq)
                .map_err(internal)?;
        }
        Ok(())
    }

    fn on_seen(
        &self,
        committee: &CommitteeId,
        marks: &[crate::ipc::ThreadSeen],
    ) -> Result<serde_json::Value, IpcError> {
        for m in marks {
            self.store
                .mark_seen(committee, m.thread, m.seen)
                .map_err(internal)?;
        }
        Ok(serde_json::json!({}))
    }

    async fn on_thread(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        thread: Seq,
        mark_seen: bool,
    ) -> Result<ThreadReply, IpcError> {
        let (_, committee) = self.session_and_committee(selector, committee)?;
        let root = self.task_root(&committee, thread).await?;
        let (roots, mut events) = self.thread_events(&committee, root).await?;
        events.sort_by_key(|e| e.seq);
        if mark_seen && let Some(last) = events.last() {
            // Showing a thread is reading it: the person has seen all of it
            // (and of the thread it was relayed into).
            self.mark_seen_all(&committee, &roots, last.seq)?;
        }
        Ok(ThreadReply {
            committee,
            root: roots[0],
            events,
        })
    }

    /// Open threads that wait on the calling session's agent (or, without
    /// a session, the named agent or every agent on the committee) or are
    /// escalated to this bridge's person. Another agent's threads are not
    /// in a session's inbox.
    ///
    /// Without a session this is the person's own read: it also lists, and
    /// keeps among the settled ones, the threads that wait on the person
    /// ([`senate_core::ThreadSummary::waits_on_person`]: something said to
    /// them they have not seen), with how far they have seen each. The rule
    /// for an agent's inbox is unchanged.
    async fn on_inbox(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        agent: Option<Name>,
        all: bool,
    ) -> Result<InboxReply, IpcError> {
        let (session, committee) = self.session_and_committee(selector, committee)?;
        let for_person = session.is_none();
        let agents = match (session, agent) {
            (Some(s), _) => vec![s.agent],
            (None, Some(name)) => {
                vec![SenatorName::new(name).map_err(|e| IpcError::bad_request(e.to_string()))?]
            }
            (None, None) => self.agents_on(&committee),
        };
        let page = self
            .api
            .threads(&committee, None)
            .await
            .map_err(server_error)?;
        let person = &self.config.person;
        let chairs = for_person
            && self
                .chair_of(&committee)
                .is_some_and(|c| c.name() == person);

        let seen: Vec<ThreadSeen> = if for_person {
            self.store
                .seen(&committee)
                .map_err(internal)?
                .into_iter()
                .map(|(thread, seen)| ThreadSeen { thread, seen })
                .collect()
        } else {
            Vec::new()
        };
        let mut reply = InboxReply {
            committee,
            agents,
            person: person.clone(),
            threads: Vec::new(),
            settled: 0,
            seen,
            at_desk: Vec::new(),
        };
        let mut threads: Vec<_> = page
            .threads
            .into_iter()
            .filter(|t| t.state != senate_core::StatusState::Archived)
            .filter(|t| {
                reply.agents.iter().any(|a| t.is_for(a))
                    || t.escalated_to.as_ref() == Some(person)
                    || for_person && t.directed_to(person).is_some()
                    || for_person && t.is_sponsored_by(person)
                    || chairs && t.to.contains(&Address::Chair)
            })
            .collect();
        // What waits on no one is left out and counted, unless asked for.
        // What waits on the person only because they have not seen it is
        // not settled, whatever the agents' rule says; sponsored threads stay
        // listed until their answer is read.
        let mut settled = 0;
        if !all {
            threads.retain(|t| {
                let waits = t.waits().is_some()
                    || for_person && reply.waits_on_person(t).is_some()
                    || (for_person
                        && t.is_sponsored_by(person)
                        && t.commission_bucket(reply.seen_of(t.root))
                            != senate_core::CommissionBucket::CompletedRead);
                settled += usize::from(!waits);
                waits
            });
        }
        reply.threads = threads;
        reply.settled = settled;
        if !for_person {
            reply.at_desk = self.desk_parked(&reply.committee, &reply.agents).await;
        }
        Ok(reply)
    }

    /// What `agents` sent to a seat on another committee that still lies
    /// on the Speaker's desk ([`ipc::DeskParked`]), oldest first: the
    /// desk's own list, so an item is gone from here once it is forwarded,
    /// answered or sent back. Best effort: an inbox does not fail, or
    /// wait long, for want of it.
    async fn desk_parked(
        &self,
        committee: &CommitteeId,
        agents: &[SenatorName],
    ) -> Vec<ipc::DeskParked> {
        let Ok(Ok(page)) =
            tokio::time::timeout(RECIPIENT_NOTE_TIMEOUT, self.api.docket(committee)).await
        else {
            return Vec::new();
        };
        let mut parked: Vec<ipc::DeskParked> = page
            .items
            .into_iter()
            .filter_map(|item| {
                let intended = item.intended?;
                let event = item.event;
                let sender = event.on_behalf_of.as_ref().unwrap_or(&event.from);
                agents
                    .iter()
                    .any(|agent| sender == &Address::senator(agent))
                    .then(|| ipc::DeskParked {
                        seq: event.seq,
                        kind: event.kind.clone(),
                        intended,
                        since: event.ts,
                        title: format::truncate_chars(&format::one_line(&event.body), 80).0,
                    })
            })
            .collect();
        parked.sort_by_key(|item| item.seq);
        parked
    }

    async fn on_catch_up(
        &self,
        selector: &SessionSelector,
        limit: Option<usize>,
    ) -> Result<CatchUpReply, IpcError> {
        let session = self.resolve(selector)?;
        let committee = self.bound(&session)?;
        let agent = session.agent.clone();
        let me = Address::senator(&agent);
        let limit = limit
            .unwrap_or(catch_up::DEFAULT_LIMIT)
            .clamp(1, api::MAX_PAGE);
        let (read_before, epoch) = self
            .api
            .cursor_with_epoch(&committee, api::CURSOR_READ, Some(&agent), false)
            .await
            .map_err(server_error)?;
        self.note_epoch(epoch.as_deref()).await;
        let generation = *self.generation.read().await;
        let page = match self.api.events(&committee, read_before, Some(limit)).await {
            Ok(page) => page,
            Err(e) => return Err(self.page_error(e).await),
        };
        self.note_epoch(page.epoch.as_deref()).await;
        // Never apply a read cursor from the previous log to reused seqs.
        let current = self.generation.read().await;
        if *current != generation
            || epoch
                .as_ref()
                .zip(page.epoch.as_ref())
                .is_some_and(|(a, b)| a != b)
        {
            return Err(IpcError::new(
                codes::SERVER,
                self.locale.pick(
                    "读取期间日志已重置，请重新调用 catch_up。",
                    "The log was reset during catch-up. Call catch_up again.",
                ),
            ));
        }
        // Read past everything on the page, including events this build
        // cannot show.
        let last = page.events.iter().filter_map(client::seq_of).max();
        let mut events = Vec::with_capacity(page.events.len());
        for value in page.events {
            match client::decode_event(value) {
                Decoded::Event(e) if e.committee == committee => events.push(*e),
                Decoded::Event(e) => tracing::warn!(
                    %committee,
                    seq = %e.seq,
                    other = %e.committee,
                    "catch_up skipped another committee's event"
                ),
                Decoded::Undecodable { seq, error } => tracing::warn!(
                    %committee,
                    seq = ?seq.map(|s| s.0),
                    "catch_up skipped an event this bridge cannot decode: {error}"
                ),
            }
        }
        let items: Vec<CatchUpItem> = catch_up::arrange(events, &me);
        let seen: Vec<ItemKey> = items
            .iter()
            .filter(|i| i.directed)
            .map(|i| (agent.clone(), i.event.committee.clone(), i.event.seq))
            .collect();
        let redelivered = !self.store.redelivered(&seen).map_err(internal)?.is_empty();
        // A companion reads without moving the agent's read position: what
        // it saw is still unread for the developer.
        if Self::is_companion(&session) {
            let reader = self.reader(&agent);
            return Ok(CatchUpReply {
                chair: self.chair_of(&committee),
                committee,
                me,
                people: reader.people,
                own: reader.own.into_iter().collect(),
                user: reader.user,
                items,
                has_more: page.has_more,
                read_before,
                read: read_before,
                redelivered,
                unsafe_ignore_execution_auth: reader.unsafe_ignore_execution_auth,
            });
        }
        let read = match last {
            Some(last) if last > read_before => self
                .api
                .put_cursor(&committee, api::CURSOR_READ, Some(&agent), last)
                .await
                .map_err(server_error)?,
            _ => read_before,
        };
        // Directed events the agent has now read need no push.
        self.store
            .read_through(
                &agent,
                &committee,
                read,
                Some((&session.session_id, session.incarnation)),
            )
            .map_err(internal)?;
        let reader = self.reader(&agent);
        Ok(CatchUpReply {
            chair: self.chair_of(&committee),
            committee,
            me,
            people: reader.people,
            own: reader.own.into_iter().collect(),
            user: reader.user,
            items,
            has_more: page.has_more,
            read_before,
            read,
            redelivered,
            unsafe_ignore_execution_auth: reader.unsafe_ignore_execution_auth,
        })
    }

    fn join_name_timeout(&self) -> IpcError {
        IpcError::new(
            codes::SERVER,
            self.locale.pick(
                "确认 senator 名称时服务器超时。",
                "The server timed out confirming the senator name.",
            ),
        )
    }

    async fn on_join(
        &self,
        selector: &SessionSelector,
        committee: CommitteeId,
        senator: Option<SenatorName>,
    ) -> Result<JoinReply, IpcError> {
        let session = self.resolve(selector)?;
        let warning = match tokio::time::timeout(Duration::from_secs(5), self.api.me()).await {
            Ok(Ok(me)) => {
                self.note_triaged(me.triaged);
                self.note_senate(&me);
                if !me.committees.is_empty() && !me.committees.contains(&committee) {
                    let known: Vec<&str> = me.committees.iter().map(CommitteeId::as_str).collect();
                    return Err(IpcError::bad_request(format!(
                        "{} cannot join `{committee}`; the server lists: {}",
                        Address::senator(&session.agent).in_text(),
                        known.join(", ")
                    )));
                }
                None
            }
            Ok(Err(e)) if senator.is_some() => return Err(server_error(e)),
            Err(_) if senator.is_some() => return Err(self.join_name_timeout()),
            Ok(Err(e)) => Some(format!(
                "could not confirm the committee with the server ({e}); joined anyway"
            )),
            Err(_) => Some("the server did not answer in time; joined anyway".to_string()),
        };
        let _binding = self.session_bindings.write().await;
        let alias = if let Some(name) = &senator {
            Some(
                tokio::time::timeout(
                    Duration::from_secs(5),
                    self.api
                        .set_alias(&session.agent, name, Some(&committee), false),
                )
                .await
                .map_err(|_| self.join_name_timeout())?
                .map_err(server_error)?,
            )
        } else {
            None
        };
        let previous = session.committee().cloned();
        let session = self
            .store
            .join_session(&session.session_id, &committee)
            .map_err(internal)?;
        self.note_delivered(&session.session_id);
        self.committees_changed.notify_one();
        self.work.notify_one();
        Ok(JoinReply {
            session_id: session.session_id,
            agent: session.agent,
            committee,
            previous,
            alias,
            warning,
        })
    }

    /// The committee a request names, else the calling session's bound one.
    fn target(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
    ) -> Result<CommitteeId, IpcError> {
        match committee {
            Some(committee) => Ok(committee),
            None => {
                let session = self.resolve(selector)?;
                self.bound(&session)
            }
        }
    }

    async fn on_memory(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        query: String,
        limit: Option<usize>,
        all: bool,
    ) -> Result<ipc::MemoryReply, IpcError> {
        let committee = self.target(selector, committee)?;
        let query = query.trim().to_string();
        let ask = api::MemoryQuery {
            q: query.clone(),
            limit: Some(
                limit
                    .unwrap_or(api::DEFAULT_SEARCH)
                    .clamp(1, api::MAX_SEARCH),
            ),
            all,
        };
        let results = match self.api.memory(&committee, &ask).await {
            Ok(results) => results,
            Err(e) => return Err(self.page_error(e).await),
        };
        Ok(ipc::MemoryReply {
            committee,
            query,
            points: results.points,
        })
    }

    /// The parent committee's context ([`crate::parent`]): this session's
    /// own committee as the Senate above has it, read with the person's
    /// token there, which stays here. Only an identified session asks, and
    /// it names no committee.
    async fn on_parent_context(
        &self,
        selector: &SessionSelector,
        ask: &crate::parent::Ask,
    ) -> Result<crate::parent::ParentContextReply, IpcError> {
        if selector.session_id.is_none() && selector.claude_pid.is_none() {
            return Err(IpcError::new(
                codes::NO_SESSION,
                self.locale.pick(
                    "读取上级委员会的上下文要从一个已登记的会话发起。",
                    "Parent committee context is read from a registered session only.",
                ),
            ));
        }
        let session = self.resolve(selector)?;
        let committee = self.bound(&session)?;
        let refused = |e: crate::parent::ParentError| IpcError::bad_request(e.message(self.locale));
        let Some(above) = &self.uplink else {
            return Err(refused(crate::parent::ParentError::NoParent));
        };
        crate::parent::read(above, &committee, ask)
            .await
            .map_err(refused)
    }

    /// A person's correction (one target and its new text) or deletion of
    /// memory points, written as them.
    async fn on_memory_edit(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        targets: Vec<Seq>,
        text: Option<String>,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        let committee = self.target(selector, committee)?;
        let (payload, body) = match (text.map(|t| t.trim().to_owned()), targets.as_slice()) {
            (Some(text), [target]) if !text.is_empty() => (
                senate_core::MemoryPayload::Correct {
                    target: *target,
                    refs: Vec::new(),
                },
                text,
            ),
            (Some(_), _) => {
                return Err(IpcError::bad_request(
                    "a correction names one point and its new text",
                ));
            }
            (None, []) => return Err(IpcError::bad_request("name the points to delete")),
            (None, _) => (
                senate_core::MemoryPayload::Delete { targets },
                String::new(),
            ),
        };
        let mut event = NewEvent::new(committee, Kind::Note, self.person(), body)
            .with_meta(meta::MEMORY, payload.to_value());
        if let Some(id) = id {
            event = event.with_id(id);
        }
        self.post(event).await
    }

    async fn on_search(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        query: String,
        limit: Option<usize>,
    ) -> Result<SearchReply, IpcError> {
        let committee = self.target(selector, committee)?;
        let query = query.trim().to_string();
        if query.is_empty() {
            return Err(IpcError::bad_request("`query` is empty"));
        }
        let limit = limit
            .unwrap_or(api::DEFAULT_SEARCH)
            .clamp(1, api::MAX_SEARCH);
        let page = match self.api.search(&committee, &query, Some(limit)).await {
            Ok(page) => page,
            Err(e) => return Err(self.page_error(e).await),
        };
        self.note_epoch(page.epoch.as_deref()).await;
        let mut events = Vec::with_capacity(page.events.len());
        for value in page.events {
            match client::decode_event(value) {
                Decoded::Event(e) if e.committee == committee => events.push(*e),
                Decoded::Event(e) => tracing::warn!(
                    %committee,
                    seq = %e.seq,
                    other = %e.committee,
                    "search skipped another committee's event"
                ),
                Decoded::Undecodable { seq, error } => tracing::warn!(
                    %committee,
                    seq = ?seq.map(|s| s.0),
                    "search skipped an event this bridge cannot decode: {error}"
                ),
            }
        }
        Ok(SearchReply {
            committee,
            query,
            events,
        })
    }

    /// An undirected `note` from the session's agent (or, without a
    /// session, the named or only agent on the committee); with `proposal`,
    /// a decision proposal ([`meta::PROPOSAL`]) for a person to confirm.
    async fn on_post(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        agent: Option<Name>,
        body: String,
        proposal: bool,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        let (session, committee) = self.session_and_committee(selector, committee)?;
        if body.trim().is_empty() {
            return Err(IpcError::bad_request("`body` is empty"));
        }
        let acting = Acting {
            committee: None,
            agent,
            as_person: false,
        };
        let from = self.speaker_for(session.as_ref(), &committee, &acting)?;
        let mut event = NewEvent::new(committee, Kind::Note, from, body);
        if proposal {
            event = event.with_meta(meta::PROPOSAL, serde_json::json!(PROPOSAL_DECISION));
        }
        if let Some(id) = id {
            event = event.with_id(id);
        }
        self.post(event).await
    }

    async fn on_duty(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        senator: Option<SenatorName>,
        duty: String,
        as_person: bool,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        let (session, committee) = self.session_and_committee(selector, committee)?;
        let acting = Acting {
            committee: None,
            agent: None,
            as_person,
        };
        let from = self.speaker_for(session.as_ref(), &committee, &acting)?;
        let senator = match (senator, from.as_senator()) {
            (Some(s), _) => s,
            (None, Some(me)) if !as_person => me.clone(),
            _ => {
                return Err(IpcError::bad_request("name the senator whose duty this is"));
            }
        };
        let payload = DutyPayload {
            senator,
            duty: senate_core::duty::normalize(&duty),
        };
        payload.check().map_err(IpcError::bad_request)?;
        let mut event = payload.note(committee, from);
        if let Some(id) = id {
            event = event.with_id(id);
        }
        self.post(event).await
    }

    /// A simulated chat message. The caller is the coding session the
    /// command runs in when there is one (an agent, which the server
    /// refuses), else the person.
    async fn on_chat_send(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        mut request: senate_core::chat_sim::SimulateChat,
    ) -> Result<senate_core::chat_sim::SimulatedChat, IpcError> {
        let (session, committee) = self.session_and_committee(selector, committee)?;
        if session.is_some() && request.as_person.is_some() {
            return Err(IpcError::new(
                codes::NOT_A_PERSON,
                self.locale.pick(
                    "会话不能以人员身份发言。",
                    "A session cannot speak as a person.",
                ),
            ));
        }
        request.by = Some(match session {
            Some(session) => session.agent,
            None => SenatorName::new(self.config.person.clone())
                .map_err(|e| IpcError::bad_request(e.to_string()))?,
        });
        self.api
            .simulate_chat(&committee, &request)
            .await
            .map_err(server_error)
    }

    async fn on_chat_thread(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        message_ref: &str,
    ) -> Result<senate_core::chat_sim::SimTranscript, IpcError> {
        let (_, committee) = self.session_and_committee(selector, committee)?;
        self.api
            .simulated_chat(&committee, message_ref)
            .await
            .map_err(server_error)
    }

    async fn on_brief(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
    ) -> Result<Brief, IpcError> {
        let committee = self.target(selector, committee)?;
        self.api.brief(&committee).await.map_err(server_error)
    }

    fn conference_actor(&self, selector: &SessionSelector) -> Result<Address, IpcError> {
        if selector == &SessionSelector::default() {
            Ok(self.person())
        } else {
            let session = self.resolve(selector)?;
            Ok(Address::senator(&session.agent))
        }
    }

    async fn on_conference_convene(
        &self,
        selector: &SessionSelector,
        topic: String,
        seats: Vec<senate_core::ConferenceSeatInput>,
        linked_threads: Vec<senate_core::LinkedThread>,
        mut review: senate_core::conference::ConferenceReview,
    ) -> Result<senate_core::ConferenceSummary, IpcError> {
        let from = self.conference_actor(selector)?;
        if selector != &SessionSelector::default()
            && let Some(bound) = self.resolve(selector)?.committee()
        {
            if review.origin.as_ref().is_some_and(|origin| origin != bound) {
                return Err(IpcError::bad_request(self.locale.pick(
                    "召集委员会必须与会话所属委员会一致",
                    "Origin must match the session committee",
                )));
            }
            review.origin = Some(bound.clone());
        }
        let summary = self
            .api
            .convene_conference(&senate_core::CreateConferenceRequest {
                review,
                topic,
                seats,
                linked_threads,
                from: Some(from),
            })
            .await
            .map_err(server_error)?;
        self.publish(WatchEvent::ConferencesChanged);
        Ok(summary)
    }

    async fn on_conference_list(
        &self,
        selector: &SessionSelector,
    ) -> Result<senate_core::ConferenceList, IpcError> {
        let _ = self.conference_actor(selector)?;
        self.api.list_conferences().await.map_err(server_error)
    }

    async fn on_conference_get(
        &self,
        selector: &SessionSelector,
        id: senate_core::ConferenceId,
    ) -> Result<senate_core::ConferenceDetail, IpcError> {
        let _ = self.conference_actor(selector)?;
        self.api.get_conference(&id).await.map_err(server_error)
    }

    async fn on_conference_rsvp(
        &self,
        selector: &SessionSelector,
        id: senate_core::ConferenceId,
        mut action: senate_core::ConferenceRsvpAction,
    ) -> Result<senate_core::ConferenceSummary, IpcError> {
        let actor = self.conference_actor(selector)?;
        match &mut action {
            senate_core::ConferenceRsvpAction::Attend { participant, .. }
                if participant.is_none() =>
            {
                *participant = Some(actor);
            }
            senate_core::ConferenceRsvpAction::Delegate { delegated_by, .. }
                if delegated_by.is_none() =>
            {
                *delegated_by = Some(actor);
            }
            _ => {}
        }
        let summary = self
            .api
            .rsvp_conference(&id, &action)
            .await
            .map_err(server_error)?;
        self.publish(WatchEvent::ConferencesChanged);
        Ok(summary)
    }

    async fn on_conference_signoff(
        &self,
        selector: &SessionSelector,
        id: senate_core::ConferenceId,
        stance: senate_core::conference::Stance,
        note: Option<String>,
        target: Option<senate_core::Locator>,
    ) -> Result<senate_core::ConferenceSummary, IpcError> {
        let request = senate_core::conference::SignoffRequest {
            from: Some(self.conference_actor(selector)?),
            stance,
            note,
            target,
        };
        let summary = self
            .api
            .signoff_conference(&id, &request)
            .await
            .map_err(server_error)?;
        self.publish(WatchEvent::ConferencesChanged);
        Ok(summary)
    }

    async fn on_conference_escalate(
        &self,
        selector: &SessionSelector,
        id: senate_core::ConferenceId,
    ) -> Result<senate_core::ConferenceSummary, IpcError> {
        let request = senate_core::conference::EscalateOverdueRequest {
            from: Some(self.conference_actor(selector)?),
        };
        self.api
            .escalate_conference(&id, &request)
            .await
            .map_err(server_error)
    }

    async fn on_conference_start(
        &self,
        selector: &SessionSelector,
        id: senate_core::ConferenceId,
    ) -> Result<senate_core::ConferenceSummary, IpcError> {
        let _ = self.conference_actor(selector)?;
        let summary = self.api.start_conference(&id).await.map_err(server_error)?;
        self.publish(WatchEvent::ConferencesChanged);
        Ok(summary)
    }

    async fn on_conference_post(
        &self,
        selector: &SessionSelector,
        id: senate_core::ConferenceId,
        body: String,
        to: Vec<Address>,
    ) -> Result<senate_core::PostConferenceEventResponse, IpcError> {
        let from = self.conference_actor(selector)?;
        let resp = self
            .api
            .post_conference_event(
                &id,
                &senate_core::PostConferenceEventRequest {
                    from,
                    body,
                    kind: None,
                    to,
                    meta: Default::default(),
                },
            )
            .await
            .map_err(server_error)?;
        self.publish(WatchEvent::ConferencesChanged);
        Ok(resp)
    }

    async fn on_conference_adjourn(
        &self,
        selector: &SessionSelector,
        id: senate_core::ConferenceId,
        summary: String,
        decisions: Vec<String>,
        action_items: Vec<senate_core::ConferenceActionItem>,
        decision: senate_core::conference::DecisionOptions,
    ) -> Result<senate_core::ConferenceSummary, IpcError> {
        let from = self.conference_actor(selector)?;
        let res = self
            .api
            .adjourn_conference(
                &id,
                &senate_core::AdjournConferenceRequest {
                    decision,
                    summary,
                    decisions,
                    action_items,
                    from: Some(from),
                },
            )
            .await
            .map_err(server_error)?;
        self.publish(WatchEvent::ConferencesChanged);
        Ok(res)
    }

    fn on_bound(&self, selector: &SessionSelector) -> Result<BoundReply, IpcError> {
        let session = self.resolve(selector)?;
        Ok(BoundReply {
            committee: session.committee().cloned(),
            session_id: session.session_id,
            cwd: Some(session.cwd),
        })
    }
}

impl Front {
    pub(crate) async fn remote_sessions(
        &self,
        attention: bool,
    ) -> anyhow::Result<Vec<crate::remote::Row>> {
        let sessions = self
            .primary()
            .on_sessions(false)
            .await
            .map_err(|error| anyhow::anyhow!("{}", error.message))?;
        Ok(sessions
            .rows
            .into_iter()
            .map(|row| crate::remote::Row {
                attention_tier: attention.then_some(row.attention_tier),
                attention_since: row.attention_since.filter(|_| attention),
                chair: attention && row.chair,
                label: row.label(),
                running: row.is_running(),
                session: row.session_id,
                alias: row.alias.map(|name| name.to_string()),
                primary: row.primary.to_string(),
                runtime: row.runtime.as_str().to_owned(),
                paused: row.paused,
                attached: row.attached,
            })
            .collect())
    }

    pub(crate) async fn remote_terminal(
        &self,
        session: &str,
        attach: bool,
        device_name: &str,
    ) -> anyhow::Result<local::Stream> {
        let shared = self.primary();
        // The input is a native session ID. Resolve the host exclusively
        // through this daemon's local session table.
        let id = shared
            .store
            .session_host(session)?
            .context("no hosted session")?;
        ensure!(
            shared.store.session_for_host(&id)?.as_deref() == Some(session)
                && !shared.hosts.unpublished(session),
            "session changed"
        );
        let paths = Paths::new(&shared.home);
        ensure!(crate::host::running(&paths, &id)?, "host is stopped");
        if attach && !self.scope_fixture && self.user_presence_auth {
            #[cfg(target_os = "macos")]
            {
                ensure!(
                    crate::app_confirmation::macos::pending_change(&shared.home).is_none(),
                    "Confirm the updated Senate trust record on the hosting Mac first"
                );
                let reason = format!(
                    "Allow writable terminal access to {session} from paired device {device_name}"
                );
                let approved = self
                    .app_confirmations
                    .authenticate_helper(
                        &shared.home,
                        Request::OpenViewer {
                            host: id.clone(),
                            writable: true,
                            attempt_id: None,
                        },
                        &crate::format::one_line(&reason),
                    )
                    .await;
                ensure!(
                    approved.is_some(),
                    "Authenticate writable attach on the hosting Mac"
                );
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = device_name;
                anyhow::bail!(
                    "Writable remote attach requires local authentication on the hosting Mac"
                );
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = device_name;
        ensure!(
            shared.store.session_host(session)?.as_ref() == Some(&id)
                && crate::host::running(&paths, &id)?,
            "session changed while waiting for terminal access"
        );
        let tty = crate::host::socket(&paths, &id);
        let path = if attach {
            tty
        } else {
            tty.with_file_name(crate::host::watch::SOCKET)
        };
        ensure!(crate::testenv::confined(&path), "host is outside test home");
        let ticket =
            crate::host::control::grant_viewer(&paths, &id, std::process::id(), attach, None)
                .await
                .map_err(|error| anyhow::anyhow!("{}", error.message))?;
        crate::host::connect_viewer(&path, &ticket).await
    }

    async fn broker_viewer(
        &self,
        host: &EventId,
        writable: bool,
        peer: Option<u32>,
        trace: Option<crate::host::diagnostics::Trace<'_>>,
    ) -> Reply {
        let Some(peer) = peer else {
            return Reply::err(IpcError::new(
                codes::NOT_A_PERSON,
                "The viewer has no verified caller",
            ));
        };
        let shared = self.primary();
        let paths = Paths::new(&shared.home);
        let binding = shared.store.session_for_host(host);
        if let Some(trace) = trace {
            let socket = crate::host::socket(&paths, host);
            let socket = if writable {
                socket
            } else {
                socket.with_file_name(crate::host::watch::SOCKET)
            };
            trace.event(
                "broker_target",
                serde_json::json!({
                    "session": binding.as_ref().ok().and_then(|session| session.as_deref()),
                    "host": host, "socket": socket,
                    "host_protocol": crate::host::protocol_version(&paths, host),
                }),
            );
        }
        match binding {
            Ok(Some(session)) if !shared.hosts.unpublished(&session) => {
                if shared.store.session_host(&session).ok().flatten().as_ref() != Some(host) {
                    return Reply::err(IpcError::bad_request("The terminal binding changed"));
                }
            }
            // A scratch terminal has no session: the person may look at
            // any of them, or take one over (`senate terminal attach`).
            Ok(None) if crate::host::scratch::is_scratch(&paths, host) => {}
            Ok(_) => {
                return Reply::err(IpcError::bad_request("The terminal is no longer published"));
            }
            Err(error) => return Reply::err(internal(error)),
        }
        if !self.scope_fixture
            && crate::host::legacy_viewer(&paths, host)
            && let Some(health) = crate::host::health(&paths, host)
        {
            return Reply::err(IpcError::new(
                codes::LEGACY_HOST,
                format!(
                    "This terminal {}. Save your work, then run senate session restart --all-outdated.",
                    health.notice()
                ),
            ));
        }
        wrap(
            crate::host::control::grant_viewer(
                &paths,
                host,
                peer,
                writable,
                trace.map(|trace| trace.id),
            )
            .await,
        )
    }
}

// ---- tasks -----------------------------------------------------------------

async fn serve_ipc(
    shared: Arc<Front>,
    listener: local::Listener,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            _ = shutdown.changed() => return,
        };
        match accepted {
            Ok((stream, _)) => {
                tokio::spawn(serve_connection(shared.clone(), stream, shutdown.clone()));
            }
            Err(e) => {
                tracing::warn!("accepting an IPC connection: {e}");
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    _ = shutdown.changed() => return,
                }
            }
        }
    }
}

async fn send_ipc_line<T: Serialize>(
    write: &mut (impl tokio::io::AsyncWrite + Unpin + Send),
    value: &T,
) -> bool {
    use tokio::io::AsyncWriteExt;

    let Ok(mut line) = serde_json::to_vec(value) else {
        return false;
    };
    line.push(b'\n');
    write.write_all(&line).await.is_ok()
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn protected_operator_class(request: &Request) -> bool {
    #[cfg(target_os = "linux")]
    if !crate::linux_scope::available() {
        return false;
    }
    approval_guard::operator_only(request)
}

async fn serve_connection(
    shared: Arc<Front>,
    stream: local::Stream,
    shutdown: watch::Receiver<bool>,
) {
    use tokio::io::AsyncWriteExt;

    // Who is calling, from the socket: for the requests only a person makes.
    #[cfg(unix)]
    let (same_owner, peer) = {
        let credentials = stream.peer_cred().ok();
        let same_owner = credentials
            .as_ref()
            .is_some_and(|cred| cred.uid() == rustix::process::geteuid().as_raw());
        let peer = credentials
            .filter(|_| same_owner)
            .and_then(|cred| cred.pid())
            .and_then(|pid| u32::try_from(pid).ok());
        (same_owner, peer)
    };
    // The pipe's client as the kernel named it at accept, which also
    // checked that it runs as this user (crate::local).
    #[cfg(windows)]
    let (same_owner, peer) = (true, Some(stream.peer_pid()));
    #[cfg(target_os = "linux")]
    let linux_peer = if crate::linux_scope::available() {
        peer.and_then(|pid| crate::linux_scope::Peer::capture(&stream, pid).ok())
    } else {
        None
    };
    let (read, mut write) = stream.into_split();
    let mut reader = tokio::io::BufReader::new(read);
    loop {
        let (reply, last) = match ipc::read_line(&mut reader).await {
            Ok(None) => return,
            Ok(Some(line)) => {
                let fixture = shared.scope_fixture
                    || (cfg!(debug_assertions) && peer == Some(std::process::id()));
                #[cfg(target_os = "macos")]
                let (line, person_peer, session_peer, signed_app, remote_operator) = {
                    use crate::mac_scope::ProofKind;
                    if let Some((ticket, body)) = line
                        .strip_prefix("SCOPE1 ")
                        .and_then(|line| line.split_once(' '))
                    {
                        let attested = shared
                            .scope
                            .as_ref()
                            .and_then(|scope| scope.consume(ticket, body.as_bytes()))
                            .filter(|(sender, _)| Some(sender.pid) == peer);
                        (
                            body,
                            attested
                                .filter(|(_, kind)| {
                                    matches!(
                                        kind,
                                        ProofKind::Operator
                                            | ProofKind::App
                                            | ProofKind::RemoteOperator
                                    )
                                })
                                .map(|(sender, _)| sender.pid),
                            attested
                                .filter(|(_, kind)| *kind == ProofKind::Session)
                                .map(|(sender, _)| sender.pid),
                            attested.is_some_and(|(_, kind)| kind == ProofKind::App),
                            attested.is_some_and(|(_, kind)| kind == ProofKind::RemoteOperator),
                        )
                    } else {
                        let permitted = peer.filter(|_| {
                            fixture || (shared.scope.is_none() && !shared.user_presence_auth)
                        });
                        let remote_operator = permitted
                            .and_then(crate::mac_scope::behind_ssh)
                            .unwrap_or(false);
                        (
                            line.as_str(),
                            permitted,
                            peer.filter(|_| fixture),
                            false,
                            remote_operator,
                        )
                    }
                };
                // A request without any proof: from a client that predates
                // them (a 0.12.3 MCP server in a session still running), or
                // an unsigned one. Its Unix peer only serves a legacy session.
                #[cfg(target_os = "macos")]
                let unproven = peer.filter(|_| session_peer.is_none());
                #[cfg(not(target_os = "macos"))]
                let unproven: Option<u32> = None;
                #[cfg(target_os = "linux")]
                let (line, person_peer, session_peer, signed_app, remote_operator) = {
                    let known = if crate::linux_scope::available() {
                        linux_peer
                            .as_ref()
                            .and_then(crate::linux_scope::Peer::classify)
                    } else {
                        peer.map(|pid| (pid, false))
                    };
                    (
                        line.as_str(),
                        known.filter(|(_, hosted)| !hosted).map(|(pid, _)| pid),
                        known.map(|(pid, _)| pid),
                        false,
                        false,
                    )
                };
                // Windows: named-pipe peers outside hosted Job Objects are
                // eligible as person_peer after refuse_agent_caller ancestry
                // checks; OpenSSH (`sshd`) ancestry sets remote_operator.
                #[cfg(windows)]
                let (line, person_peer, session_peer, signed_app, remote_operator) = {
                    if fixture {
                        (line.as_str(), peer, peer, false, false)
                    } else {
                        let hosted = shared.scope.as_ref().is_some_and(|scope| {
                            peer.is_some_and(|pid| scope.contains_process(pid).unwrap_or(true))
                        });
                        let candidate = peer.filter(|_| !hosted);
                        let (person_peer, remote_operator) = match candidate {
                            Some(pid) => match crate::win_scope::behind_ssh(pid) {
                                Some(is_ssh) => (Some(pid), is_ssh),
                                None => (None, false),
                            },
                            None => (None, false),
                        };
                        (line.as_str(), person_peer, peer, false, remote_operator)
                    }
                };
                #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
                let (line, person_peer, session_peer, signed_app, remote_operator) =
                    (line.as_str(), peer, peer, false, false);
                let mut decoded = serde_json::from_str::<Request>(line);
                #[cfg(target_os = "macos")]
                let person_peer = if decoded
                    .as_ref()
                    .is_ok_and(approval_guard::advisory_host_action)
                {
                    person_peer.or(peer)
                } else {
                    person_peer
                };
                let origin = if signed_app { "app" } else { "person-terminal" };
                let identity_refusal = if fixture {
                    None
                } else {
                    decoded.as_mut().ok().and_then(|request| {
                        if let Request::HostedSessionEnd {
                            host_id,
                            session_id,
                        } = request
                        {
                            let runtime = shared.primary();
                            let paths = Paths::new(&runtime.home);
                            let owner = crate::host::host_owner(&paths, host_id);
                            let bound = runtime.store.session_host(session_id).ok().flatten();
                            // A host from before process bindings (a legacy
                            // session's) recorded no owner and sends no proof.
                            let legacy = || {
                                runtime
                                    .store
                                    .session(session_id)
                                    .ok()
                                    .flatten()
                                    .is_some_and(|session| {
                                        unproven.is_some() && shared.is_legacy(&session)
                                    })
                            };
                            let verified = bound.as_ref() == Some(host_id)
                                && (owner.is_some_and(|owner| {
                                    Some(owner.pid) == session_peer && owner.live()
                                }) || legacy());
                            return (!verified).then(|| {
                                IpcError::bad_request(
                                    "The caller is not the session's terminal host",
                                )
                            });
                        }
                        let role_proof = approval_guard::requires_role_proof(request);
                        if !approval_guard::request_effect(request).requires_operator()
                            && let Some(selector) = front::selector_mut(request)
                                .filter(|selector| **selector != SessionSelector::default())
                        {
                            let verified = if role_proof {
                                shared.verify_bound_selector(session_peer, unproven, selector)
                            } else {
                                shared.verify_selector_owner(session_peer, unproven, selector)
                            };
                            return match verified {
                                Ok(session_id) => {
                                    *selector = SessionSelector {
                                        session_id: Some(session_id),
                                        claude_pid: None,
                                    };
                                    None
                                }
                                Err(error) => Some(error),
                            };
                        }
                        approval_guard::session_id_claim(request).and_then(|id| {
                            let selector = SessionSelector {
                                session_id: Some(id.to_owned()),
                                claude_pid: None,
                            };
                            shared
                                .verify_selector_owner(session_peer, unproven, &selector)
                                .err()
                        })
                    })
                };
                let diagnostic_paths;
                let viewer_trace = match &decoded {
                    Ok(Request::OpenViewer {
                        host,
                        writable,
                        attempt_id: Some(id),
                    }) => {
                        diagnostic_paths = Paths::new(&shared.primary().home);
                        let trace =
                            crate::host::diagnostics::Trace::new(&diagnostic_paths, *id, "daemon");
                        trace.event("request", serde_json::json!({
                            "host": host, "writable": writable, "peer_pid": peer, "caller_pid": person_peer,
                            "origin": if remote_operator { "ssh" } else { origin },
                        }));
                        Some(trace)
                    }
                    _ => None,
                };
                match decoded {
                    Ok(_) if let Some(error) = identity_refusal => (Reply::err(error), false),
                    Ok(request)
                        if shared.user_presence_auth
                            && remote_operator
                            && approval_guard::refused_behind_ssh(&request) =>
                    {
                        if let Some(trace) = viewer_trace {
                            trace.event("authorization", serde_json::json!({"outcome": "auth_refused", "reason": "ssh"}));
                        }
                        tracing::warn!("refused a person write from behind SSH");
                        (Reply::err(approval_guard::behind_ssh_refusal()), false)
                    }
                    // A desk worker asking for an execution authorization:
                    // its proxy, or the person's one-shot confirmation.
                    Ok(request) if approval_guard::person_confirmed_for_agent(&request) => {
                        let reply = Box::pin(shared.agent_initiated_dispatch(
                            approval_guard::PresencePeer {
                                operator: person_peer,
                                session: session_peer,
                                signed_app,
                                remote_operator,
                            },
                            fixture,
                            request,
                            &mut reader,
                            shutdown.clone(),
                        ))
                        .await;
                        (reply, false)
                    }
                    Ok(request)
                        if crate::app_confirmation::required(&request)
                            && !approval_guard::advisory_host_action(&request)
                            && (!fixture
                                || crate::app_confirmation::fixture_requires_confirmation(
                                    &request,
                                )) =>
                    {
                        let reply = Box::pin(approval_guard::VERIFIED_ORIGIN.scope(
                            origin,
                            shared.app_confirmed_dispatch(
                                approval_guard::PresencePeer {
                                    operator: person_peer,
                                    session: session_peer,
                                    signed_app,
                                    remote_operator,
                                },
                                request,
                                &mut reader,
                                shutdown.clone(),
                            ),
                        ))
                        .await;
                        (reply, false)
                    }
                    Ok(Request::RemoteControl { command }) => {
                        let reply = match shared
                            .refuse_agent_caller(
                                person_peer,
                                "Use your Senate MCP tools or ask the person to manage remote device pairing from their own terminal",
                            )
                            .await
                        {
                            Err(error) => Reply::err(error),
                            Ok(()) => shared.dispatch_remote_control(command),
                        };
                        (reply, false)
                    }
                    Ok(Request::OpenViewer { host, writable, .. }) => {
                        let trace = viewer_trace;
                        let authorized = if shared.scope_fixture {
                            Ok(())
                        } else {
                            shared
                                .refuse_agent_caller(
                                    person_peer,
                                    "Use your Senate MCP tools or ask the person to open the viewer from their own terminal",
                                )
                                .await
                        };
                        // Apply the same proof requirement as the broker even in fixtures.
                        let admitted = authorized.is_ok() && person_peer.is_some();
                        if let Some(trace) = trace {
                            trace.event("authorization", serde_json::json!({
                                "outcome": if admitted { "authorized" } else { "auth_refused" },
                            }));
                        }
                        let reply = match authorized {
                            Ok(()) => shared.broker_viewer(&host, writable, person_peer, trace).await,
                            Err(error) => Reply::err(error),
                        };
                        if let Some(trace) = trace {
                            let outcome = match reply.error.as_ref().map(|error| error.code.as_str()) {
                                None => "granted",
                                Some(codes::LEGACY_HOST) => "legacy_socket",
                                Some(codes::VIEWER_HOST_UNREACHABLE) => "host_unreachable",
                                Some(_) if !admitted => "auth_refused",
                                Some(_) => "broker_refused",
                            };
                            trace.event("broker_result", serde_json::json!({"outcome": outcome}));
                        }
                        (reply, false)
                    }
                    Ok(Request::Watch { app }) => {
                        if !shared.scope_fixture
                            && let Err(error) = shared
                                .refuse_agent_caller(
                                    person_peer,
                                    "Watch the Senate from your terminal or the Senate app",
                                )
                                .await
                        {
                            send_ipc_line(&mut write, &Reply::err(error)).await;
                            return;
                        }

                        // An app that shows notifications itself keeps the
                        // daemon quiet while it is connected.
                        let _guard = (app && (signed_app || shared.scope_fixture))
                            .then(|| AppClient::enter(shared.app_clients()));
                        serve_watch(&shared, reader, write, shutdown).await;
                        return;
                    }
                    Ok(request @ Request::SessionDrop { .. }) => {
                        let mut shutdown = shutdown.clone();
                        tokio::select! {
                            () = Box::pin(session_drop::serve(&shared, person_peer, request, reader, write)) => {}
                            _ = shutdown.changed() => {}
                        }
                        return;
                    }
                    Ok(Request::ActivityWatch { committees, after }) => {
                        match shared
                            .refuse_agent_caller(
                                person_peer,
                                "Read committee activity from your own terminal or the Senate app",
                            )
                            .await
                        {
                            Ok(()) => {
                                Box::pin(activity::serve(
                                    shared.primary(),
                                    committees,
                                    after,
                                    reader,
                                    write,
                                    shutdown,
                                ))
                                .await
                            }
                            Err(error) => {
                                send_ipc_line(&mut write, &Reply::err(error)).await;
                            }
                        }
                        return;
                    }
                    Ok(Request::TimelineWatch { session_id, after }) => {
                        match shared
                        .refuse_agent_caller(person_peer, "Stream session transcripts from your own terminal or the Senate app")
                        .await
                    {
                        Ok(()) => {
                            session_timeline::serve(
                                shared.primary(),
                                session_id,
                                after,
                                reader,
                                write,
                                shutdown,
                            )
                            .await
                        }
                        Err(refused) => {
                            send_ipc_line(&mut write, &Reply::err(refused)).await;
                        }
                    }
                        return;
                    }
                    Ok(request @ (Request::Hook(_) | Request::SessionHook(_))) => {
                        let (mut report, native) = match request {
                            Request::Hook(report) => (report, false),
                            Request::SessionHook(report) => (report, true),
                            _ => unreachable!(),
                        };
                        // A legacy session's hooks are taken as before the
                        // bindings: its process is not bound until restart.
                        let legacy = shared
                            .primary()
                            .store
                            .session(&report.session_id)
                            .ok()
                            .flatten()
                            .is_some_and(|session| shared.is_legacy(&session));
                        let hook_peer = if legacy {
                            session_peer.or(unproven)
                        } else {
                            session_peer
                        };
                        let checked = shared
                            .bind_hook_process_claims(hook_peer, &mut report)
                            .await
                            .and_then(|()| {
                                if fixture || legacy {
                                    Ok(())
                                } else {
                                    shared.record_hook_owner(session_peer, &report, native)
                                }
                            });
                        let reply = match checked {
                            Ok(()) => {
                                let verified = if native {
                                    Request::SessionHook(report)
                                } else {
                                    Request::Hook(report)
                                };
                                Box::pin(shared.dispatch(verified)).await
                            }
                            Err(error) => Reply::err(error),
                        };
                        (reply, false)
                    }
                    Ok(Request::CallerSession) => (wrap(shared.caller_session(session_peer)), false),
                    Ok(Request::Whoami { session }) => (wrap(Box::pin(shared.whoami(session_peer, &session)).await), false),
                    Ok(Request::Sessions) => {
                        let person = shared
                        .refuse_agent_caller(person_peer, "Read session transcript titles from your own terminal or the Senate app")
                        .await
                        .is_ok();
                        (wrap(shared.primary().on_sessions(person).await), false)
                    }
                    Ok(Request::DeskDecide {
                        committee,
                        seq,
                        item_id,
                        id,
                        decision,
                    }) => {
                        let reply = match shared
                            .refuse_agent_caller(
                                person_peer,
                                "Use your Senate MCP tools or ask the person to decide a desk request from their own terminal or the Senate app",
                            )
                            .await
                        {
                            Ok(()) => wrap(
                                shared
                                    .primary()
                                    .on_desk_decide(committee, seq, item_id, id, decision, None)
                                    .await,
                            ),
                            Err(error) => Reply::err(error),
                        };
                        (reply, false)
                    }
                    // The person's own acts (see approval_guard::person_only):
                    // refused from inside a coding session's process tree. One
                    // boxed arm keeps this connection's future small.
                    Ok(Request::ObserveAdmin { .. } | Request::SetCard { .. }) if !same_owner => (
                        Reply::err(IpcError::bad_request(
                            "Observe grants require the daemon's local user",
                        )),
                        false,
                    ),
                    Ok(Request::SetCard {
                        session,
                        target,
                        document,
                    }) if session != SessionSelector::default() => {
                        let _binding = shared.primary().session_bindings.read().await;
                        let reply = match shared.primary().resolve_with_activity(&session, false) {
                            Ok(session) => {
                                let result = if fixture {
                                    shared.verify_card_session(peer, &session).await
                                } else {
                                    shared.verify_session_instance(session_peer, &session)
                                };
                                match result {
                                    Ok(()) => wrap(
                                        Box::pin(shared.set_observer_card(
                                            Some(session),
                                            target,
                                            &document,
                                        ))
                                        .await,
                                    ),
                                    Err(error) => Reply::err(error),
                                }
                            }
                            Err(error) => Reply::err(error),
                        };
                        (reply, false)
                    }
                    Ok(request) if let Some(guidance) = approval_guard::person_only_in(&request, shared.primary().config.locale) => (
                        Box::pin(approval_guard::VERIFIED_ORIGIN.scope(
                            origin,
                            shared.guarded_dispatch(person_peer, guidance, request),
                        ))
                        .await,
                        false,
                    ),
                    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                    Ok(request) if !shared.scope_fixture && protected_operator_class(&request) => (
                        Box::pin(approval_guard::VERIFIED_ORIGIN.scope(
                            origin,
                            shared.guarded_dispatch(
                                person_peer,
                                "Use your Senate MCP tools or ask the person to run this command from their own terminal or the Senate app",
                                request,
                            ),
                        ))
                        .await,
                        false,
                    ),
                    Ok(request)
                        if !fixture && approval_guard::session_selector(&request).is_some() =>
                    {
                        (
                            Box::pin(
                                approval_guard::VERIFIED_ORIGIN
                                    .scope("session", shared.dispatch(request)),
                            )
                            .await,
                            false,
                        )
                    }
                    Ok(request) => {
                        let fallback_origin = if !fixture {
                            "unverified"
                        } else if approval_guard::session_selector(&request).is_some() {
                            "session"
                        } else {
                            origin
                        };
                        (
                            approval_guard::VERIFIED_ORIGIN
                                .scope(fallback_origin, shared.dispatch(request))
                                .await,
                            false,
                        )
                    }
                    Err(e) => (
                        Reply::err(IpcError::bad_request(format!("unreadable request: {e}"))),
                        false,
                    ),
                }
            }
            Err(e) => (Reply::err(IpcError::bad_request(e.to_string())), true),
        };
        let mut out = match serde_json::to_string(&reply) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("encoding an IPC reply: {e}");
                return;
            }
        };
        out.push('\n');
        if write.write_all(out.as_bytes()).await.is_err() || last {
            return;
        }
    }
}

/// A `watch` connection: the reply, a snapshot (status, pending
/// approvals), then every [`WatchEvent`] until the client closes or the
/// daemon stops. Anything the client sends is ignored.
async fn serve_watch(
    shared: &Front,
    mut reader: impl tokio::io::AsyncBufRead + Unpin + Send,
    mut write: impl tokio::io::AsyncWrite + Unpin + Send,
    mut shutdown: watch::Receiver<bool>,
) {
    use tokio::io::AsyncWriteExt;

    async fn send<T: Serialize>(
        write: &mut (impl tokio::io::AsyncWrite + Unpin + Send),
        value: &T,
    ) -> bool {
        let Ok(mut line) = serde_json::to_string(value) else {
            return false;
        };
        line.push('\n');
        write.write_all(line.as_bytes()).await.is_ok()
    }

    // Subscribe before the snapshot, so nothing falls between the two.
    let mut events = shared.watch().subscribe();
    if !send(
        &mut write,
        &Reply::ok(&serde_json::json!({"watching": true})),
    )
    .await
    {
        return;
    }
    let mut snapshot = Vec::new();
    match shared.status() {
        Ok(status) => snapshot.push(WatchEvent::Status(Box::new(status))),
        Err(e) => tracing::debug!("status for a new watcher: {e}"),
    }
    snapshot.extend(
        shared
            .relay()
            .list()
            .into_iter()
            .map(|a| WatchEvent::ApprovalRequested(Box::new(a))),
    );
    for event in &snapshot {
        if !send(&mut write, event).await {
            return;
        }
    }
    loop {
        let event = tokio::select! {
            event = events.recv() => match event {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(missed)) => WatchEvent::Lagged { missed },
                Err(broadcast::error::RecvError::Closed) => return,
            },
            line = ipc::read_line(&mut reader) => match line {
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => return,
            },
            _ = shutdown.changed() => return,
        };
        if !send(&mut write, &event).await {
            return;
        }
    }
}

/// Start a handler's future on the heap, made in a frame of its own.
///
/// The daemon's dispatch is one `match` over every request, awaiting a
/// handler in each arm. An unoptimised build gives every one of those
/// futures its own place in dispatch's stack frame, used or not, and again
/// in each frame above it: about 750 KiB for dispatch alone, on a 2 MiB
/// worker stack, before a handler had run. Here the future exists only in
/// this function's frame, which is gone before the future is polled; the
/// caller keeps a pointer.
#[inline(never)]
pub(crate) fn on_heap<'a, T, F>(
    make: impl FnOnce() -> F,
) -> std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>
where
    F: Future<Output = T> + Send + 'a,
{
    Box::pin(make())
}

async fn supervise(shared: Arc<Shared>, mut shutdown: watch::Receiver<bool>) {
    loop {
        shared.reconcile();
        tokio::select! {
            _ = shared.committees_changed.notified() => {}
            _ = shutdown.changed() => break,
        }
    }
    let tasks = shared.stop_all();
    for task in tasks {
        if tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .is_err()
        {
            tracing::warn!("a stream worker did not stop in time");
        }
    }
}

async fn batcher(shared: Arc<Shared>, mut shutdown: watch::Receiver<bool>) {
    // When a session held back by spacing or a retry becomes ready.
    let mut due: Option<Instant> = None;
    let mut team = tokio::time::interval(secretary_work::REMINDER_POLL);
    team.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut sent = BTreeSet::new();
    loop {
        let ready = async {
            match due {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let woken = tokio::select! {
            _ = shared.work.notified() => true,
            _ = ready => false,
            _ = team.tick() => {
                if let Err(e) = shared.push_secretary_reminders(&mut sent).await {
                    tracing::debug!("secretary reminder delivery failed: {e}");
                }
                continue;
            }
            _ = shutdown.changed() => return,
        };
        if woken {
            // Close the batch once directed events stop arriving, or at the cap.
            let deadline = Instant::now() + shared.timing.batch_max_wait;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(shared.timing.batch_window) => break,
                    _ = shared.work.notified() => {
                        if Instant::now() >= deadline {
                            break;
                        }
                    }
                    _ = shutdown.changed() => return,
                }
            }
        }
        due = match shared.delivery_pass().await {
            Ok(due) => due,
            Err(e) => {
                tracing::warn!("delivery pass failed: {e:#}");
                None
            }
        };
    }
}

async fn checkpointer(shared: Arc<Shared>, mut shutdown: watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(shared.timing.checkpoint_poll);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => shared.poll_checkpoints().await,
            _ = shutdown.changed() => return,
        }
    }
}

impl Shared {
    /// Resolve the worktree from a live process already bound to the session.
    /// The hook's git_root/cwd claims are not checkpoint paths.
    fn checkpoint_cwd(&self, session: &Session) -> Option<PathBuf> {
        if self.scope_fixture {
            return Some(session.git_root.as_ref().unwrap_or(&session.cwd).clone());
        }
        let owner = match self.store.session_host(&session.session_id).ok()? {
            Some(host) => crate::host::actor_owner(&Paths::new(&self.home), &host)?,
            None => self
                .store
                .verified_native_owner(&session.session_id)
                .ok()??,
        };
        if !owner.live() {
            return None;
        }
        let cwd = kernel_process::cwd(owner.pid).ok()?;
        if !owner.live() {
            return None;
        }
        for candidate in cwd.ancestors() {
            let dir = crate::safe_path::Directory::open(candidate).ok()?;
            if dir.has_git_entry().ok()? {
                return Some(candidate.to_path_buf());
            }
        }
        None
    }
}

/// The one line a session is told when its worktree's branch changed under
/// it: where it is bound now.
fn rebind_note(locale: Locale, branch: Option<&str>, committee: Option<&CommitteeId>) -> String {
    let (zh_at, en_at) = match branch {
        Some(b) => (
            format!("分支已切换到 `{b}`"),
            format!("The branch changed to `{b}`"),
        ),
        None => (
            "HEAD 已分离（detached）".to_string(),
            "HEAD is now detached".to_string(),
        ),
    };
    match (locale, committee) {
        (Locale::Zh, Some(c)) => format!("{zh_at}：这个会话现在绑定到 {c}。"),
        (Locale::En, Some(c)) => format!("{en_at}: this session is now bound to {c}."),
        (Locale::Zh, None) => format!(
            "{zh_at}：这个会话不再绑定任何委员会（这个分支没有保存的绑定；\
             `senate join <committee>` 可以绑定）。"
        ),
        (Locale::En, None) => format!(
            "{en_at}: this session is no longer bound to a committee (nothing is saved for \
             this branch; `senate join <committee>` binds it)."
        ),
    }
}

/// A checkpoint's body when the agent gave none: the first line of
/// `PROGRESS.md` that says something, else where the worktree is.
fn default_summary(payload: &CheckpointPayload) -> String {
    let line = payload.files.progress.as_deref().and_then(|p| {
        p.lines()
            .map(|l| l.trim().trim_start_matches(['#', '-', '*', ' ']).trim())
            .find(|l| !l.is_empty())
            .map(|l| format::truncate_chars(l, 120).0)
    });
    line.unwrap_or_else(|| {
        format!(
            "checkpoint · {} · {}",
            payload.trigger.as_str(),
            payload.at()
        )
    })
}

async fn sweeper(shared: Arc<Shared>, mut shutdown: watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(shared.timing.sweep);
    tick.tick().await;
    loop {
        tokio::select! {
            _ = tick.tick() => {
                shared.sweep_once();
                shared.reconcile_approvals();
                shared.publish_status();
            }
            _ = shutdown.changed() => return,
        }
    }
}

async fn host_notices(shared: Arc<Shared>, mut shutdown: watch::Receiver<bool>) {
    let publish = async {
        let mut retry = tokio::time::interval(shared.timing.sweep);
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shared.host_notices_ready.notified() => {},
                _ = retry.tick() => {},
            }
            shared.flush_host_notices().await;
        }
    };
    tokio::select! {
        _ = publish => {},
        _ = shutdown.changed() => {},
    }
}

/// Who a request that may come without a session acts as.
#[derive(Debug, Clone, Default)]
struct Acting {
    /// Act on this committee, with or without a session.
    committee: Option<CommitteeId>,
    /// Without a session: which of this bridge's agents.
    agent: Option<Name>,
    /// As the person rather than an agent.
    as_person: bool,
}

/// `escalate` named a senator that is not one of the Senate's people.
fn not_a_person(name: &Name, locale: Locale) -> String {
    let who = Address::senior(name).in_text();
    match locale {
        Locale::Zh => format!(
            "{who} 不是这个 Senate 的人；escalate 把 thread 交给一个人，写作 senator::<person>。"
        ),
        Locale::En => format!(
            "{who} is not a person of this Senate; escalate hands a thread to a person, written \
             senator::<person>."
        ),
    }
}

/// The refusal an agent reads when `senator::*` could reach several
/// agents: the candidates as mentions, and what to do.
pub fn ambiguous_message(candidates: &[SenatorName], locale: Locale) -> String {
    let list = candidates
        .iter()
        .map(|c| Address::senator(c).in_text())
        .collect::<Vec<_>>()
        .join(", ");
    let any = Address::any_agent().in_text();
    match locale {
        Locale::Zh => {
            format!(
                "{any} 在这个委员会有好几个 agent 可以接：{list}。在 `to` 里写明其中一个，再问一次。"
            )
        }
        Locale::En => format!(
            "{any} could reach several agents on this committee: {list}. Name one of them in \
             `to` and ask again."
        ),
    }
}

/// Whether `event` is the Speaker's answer for `me` given while it had
/// taken over for it (`meta.takeover`): the thread is answered, and the
/// hand-back note lists it when that agent returns. A provisional answer is
/// no answer. An answer for another agent of the same person does not count.
fn answered_for_me_in_takeover(event: &Event, me: &SenatorName) -> bool {
    event.kind == Kind::Answer
        && event.from == Address::Speaker
        && event.on_behalf_of.as_ref() == Some(&Address::senator(me))
        && event.meta.get(meta::TAKEOVER).and_then(|v| v.as_bool()) == Some(true)
        && !is_provisional(event)
}

/// Whether `event` is an answer one of `me`'s secretaries gave for it
/// while it was away (not this machine's own companion, whose question is
/// settled where it runs): the hand-back lists it.
fn answered_for_me_by_a_secretary(
    event: &Event,
    me: &SenatorName,
    companion: &SenatorName,
) -> bool {
    event.kind == Kind::Answer
        && format::secretary_answer(event)
            .is_some_and(|(principal, secretary)| principal == me && secretary != companion)
}

/// What a committee that is archived says to a spawn, a join, a seat or a
/// desk that would use it.
pub(crate) fn archived_refusal(committee: &CommitteeId, locale: Locale) -> String {
    locale.pick(
        format!("委员会 {committee} 已归档；用 `senate committees unarchive {committee}` 恢复它。"),
        format!(
            "committee {committee} is archived; `senate committees unarchive {committee}` restores it"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_hook_warnings_expire_independently_of_the_drop_totals() {
        let received = Instant::now();
        let at = chrono::Utc::now();
        let mut drops = HookDrops::default();
        let host = EventId::new();
        let first = HookDropReport {
            kind: crate::hook::HookKind::SessionStart,
            runtime_hint: Some(Runtime::Claude),
            host_id: Some(host.clone()),
            parent_pid: 1,
        };
        drops.record(&first, received, at);
        let next_host = EventId::new();
        let next = HookDropReport {
            host_id: Some(next_host.clone()),
            ..first
        };
        let next_at = at + chrono::TimeDelta::seconds(1);
        drops.record(&next, received + Duration::from_secs(1), next_at);

        // An earlier hook can finish after a timeout has been recorded.
        drops.clear(&host, received - Duration::from_millis(1));
        let expires = received + HookDrops::HOST_WARNING_AGE;
        let active = drops.active_hosts(expires - Duration::from_millis(1));
        assert_eq!(active.get(&host), Some(&at));
        assert_eq!(active.get(&next_host), Some(&next_at));
        assert_eq!(
            drops.active_hosts(expires),
            BTreeMap::from([(next_host, next_at)])
        );
        assert_eq!(drops.count, 2);
        assert_eq!(drops.last, Some((next_at, next)));
    }

    #[test]
    fn hook_drop_logging_is_throttled_without_losing_reports() {
        let began = Instant::now();
        let at = chrono::Utc::now();
        let mut drops = HookDrops::default();
        let mut report = HookDropReport {
            kind: crate::hook::HookKind::SessionEnd,
            runtime_hint: None,
            host_id: None,
            parent_pid: 1,
        };
        assert!(drops.record(&report, began, at));
        report.parent_pid = 2;
        assert!(!drops.record(&report, began + Duration::from_secs(1), at));
        assert_eq!(drops.count, 2);
        assert_eq!(drops.last, Some((at, report.clone())));
        assert!(drops.record(&report, began + HookDrops::LOG_INTERVAL, at));
        assert_eq!(drops.count, 3);
    }

    #[test]
    fn retries_back_off_to_the_cap() {
        let t = Timing::default();
        let delays: Vec<u64> = (1..=7).map(|n| retry_delay(&t, n).as_secs()).collect();
        assert_eq!(delays, [5, 10, 20, 40, 60, 60, 60]);
    }

    #[test]
    fn the_brief_context_fits_its_bound_or_is_left_out() {
        let f = CommitteeId::new("refund-v2").unwrap();
        let pm: Address = "senator::pm".parse().unwrap();
        let events: Vec<Event> = (1..=40)
            .map(|i| {
                NewEvent::new(f.clone(), Kind::Decision, pm.clone(), "x".repeat(100))
                    .into_event(Seq(i), chrono::Utc::now())
            })
            .collect();
        let brief = Brief::from_events(f, &events);
        for locale in Locale::ALL {
            for max in [600, 1_000, 6_000] {
                let text = brief_context(&brief, max, locale).unwrap();
                assert!(format::char_len(&text) <= max, "{max}");
                // The brief itself is core's, in the same language.
                let md = brief.to_markdown(locale, 100_000);
                let title = md.lines().next().unwrap();
                assert!(text.contains(title), "{title} in {text}");
            }
            assert_eq!(brief_context(&brief, 300, locale), None);
        }
        let zh = brief_context(&brief, 6_000, Locale::Zh).unwrap();
        assert!(zh.starts_with("[senate] 下面 `refund-v2` 的简报"));
        let en = brief_context(&brief, 6_000, Locale::En).unwrap();
        assert!(en.starts_with("[senate] The brief of `refund-v2` below"));
    }

    #[test]
    fn the_orientation_names_the_agent_and_the_senate() {
        // The Senate is named by its path (no presider, no nesting): before
        // `/v1/me` has answered it is "this Senate".
        let c = CommitteeId::new("refund-v2").unwrap();
        let agent: SenatorName = "codex".parse().unwrap();
        let en = orientation(&c, &agent, None, None, false, Locale::En);
        assert!(en.contains("committee `refund-v2` of this Senate as [senator::codex]"));
        let path: SenatePath = "acme/north-desk".parse().unwrap();
        let reviewer: SenatorName = "reviewer".parse().unwrap();
        let en = orientation(&c, &reviewer, Some(&path), None, false, Locale::En);
        assert!(
            en.contains(
                "committee `refund-v2` of the Senate [acme/north-desk] as [senator::reviewer]"
            ),
            "{en}"
        );
        let zh = orientation(&c, &reviewer, Some(&path), None, false, Locale::Zh);
        assert!(
            zh.contains(
                "已加入 Senate [acme/north-desk] 的委员会 `refund-v2`，身份是 [senator::reviewer]"
            ),
            "{zh}"
        );
    }

    #[test]
    fn the_orientation_says_the_person_can_speak_from_a_terminal() {
        let c = CommitteeId::new("refund-v2").unwrap();
        let agent: SenatorName = "codex".parse().unwrap();
        let en = orientation(&c, &agent, None, None, false, Locale::En);
        assert!(
            en.contains("`senate ask`, `senate tell` and `senate reply`"),
            "{en}"
        );
        let zh = orientation(&c, &agent, None, None, false, Locale::Zh);
        assert!(
            zh.contains("`senate ask`、`senate tell`、`senate reply`"),
            "{zh}"
        );
    }

    #[test]
    fn a_starting_session_is_told_which_threads_wait_on_it() {
        let c = CommitteeId::new("refund-v2").unwrap();
        assert_eq!(owed_line(&c, &[], Locale::En), None);
        assert_eq!(
            owed_line(&c, &[Seq(27), Seq(31)], Locale::En).unwrap(),
            "[senate] 2 thread(s) on `refund-v2` wait on you: seq 27, seq 31. \
             mcp__senate__inbox lists them with their state; mcp__senate__thread reads one in \
             full."
        );
        // A long list names the oldest and counts the rest.
        let many: Vec<Seq> = (1..=20).map(Seq).collect();
        let en = owed_line(&c, &many, Locale::En).unwrap();
        assert!(en.contains("20 thread(s)"), "{en}");
        assert!(en.contains("seq 12, and 8 more."), "{en}");
        assert!(!en.contains("seq 13"), "{en}");
        let zh = owed_line(&c, &many, Locale::Zh).unwrap();
        assert!(zh.contains("有 20 个 thread 在等你"), "{zh}");
        assert!(zh.contains("seq 12，另有 8 个。"), "{zh}");
    }

    #[test]
    fn the_orientation_mentions_the_chat_only_when_a_group_is_bound() {
        let c = CommitteeId::new("refund-v2").unwrap();
        let agent: SenatorName = "codex".parse().unwrap();
        let line = |chat, l| orientation(&c, &agent, None, None, chat, l);
        assert!(
            line(true, Locale::En)
                .contains("Speaker, and people in the committee's chat reach you")
        );
        assert!(
            line(false, Locale::En).contains("Teammates' agents and the Speaker reach you here")
        );
        assert!(!line(false, Locale::En).contains("chat"));
        assert!(line(true, Locale::Zh).contains("Speaker 和委员会聊天群里的人会以"));
        assert!(line(false, Locale::Zh).contains("队友的 agent 和 Speaker 会以"));
        assert!(!line(false, Locale::Zh).contains("聊天"));
    }

    #[test]
    fn detects_ephemeral_agy_swarm_worktree_paths() {
        assert!(is_ephemeral_agy_worktree(Path::new(
            "/Users/alice/.gemini/antigravity-cli/worktrees/442df79f-a565-400b-a774-dbeece66f1e6/swarm-dial-layer-7bd2676c"
        )));
        assert!(!is_ephemeral_agy_worktree(Path::new(
            "/Users/alice/Developer/WeNext/commons"
        )));
        assert!(!is_ephemeral_agy_worktree(Path::new(
            "/private/tmp/senate-worktree"
        )));
    }

    #[test]
    fn an_ambiguous_recipient_reads_as_a_choice() {
        let candidates: Vec<SenatorName> =
            vec!["copilot".parse().unwrap(), "aider".parse().unwrap()];
        assert_eq!(
            ambiguous_message(&candidates, Locale::En),
            "[senator::*] could reach several agents on this committee: [senator::copilot], \
             [senator::aider]. Name one of them in `to` and ask again."
        );
        assert!(ambiguous_message(&candidates, Locale::Zh).starts_with(
            "[senator::*] 在这个委员会有好几个 agent 可以接：[senator::copilot], [senator::aider]"
        ));
    }

    #[test]
    fn escalating_to_an_agent_is_refused_in_either_language() {
        let copilot = Name::new("copilot").unwrap();
        assert_eq!(
            not_a_person(&copilot, Locale::En),
            "[senator::copilot] is not a person of this Senate; escalate hands a thread to a \
             person, written senator::<person>."
        );
        assert!(
            not_a_person(&copilot, Locale::Zh)
                .starts_with("[senator::copilot] 不是这个 Senate 的人")
        );
    }
}
