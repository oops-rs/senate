//! Committee log previews for the local app. The server remains the source of
//! truth for permissions and for replay. A watcher attaches to the existing
//! intake bus before reading a head, so a write racing replay is seen either
//! in the replay or on the bus (and deduplicated by committee and seq).
//!
//! On a compute node a watcher gets the control plane's stream of them
//! instead ([`relay`]).

use std::sync::Weak;

use eventsource_stream::Eventsource;
use futures::StreamExt;
use senate_core::{StatusState, ThreadSummary};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{OnceCell, broadcast};

use super::*;
use crate::ipc::{ActivityBatch, ActivityEntry, CommitteeThread, CommitteeThreadPage, StreamState};
use crate::remote::{AppStream, Refused, SILENCE_LIMIT};
use crate::thread_state;

const BACKLOG: u64 = 4096;
const BATCH_SIZE: usize = 32;
const COALESCE: Duration = Duration::from_millis(40);
/// How long a feed waits after a stream that brought something, and between
/// two looks at what may let it go on.
const FOLLOW_RETRY: Duration = Duration::from_millis(250);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Threads read at a time once the first page was not enough, and the most
/// pages read for one answer. The next one goes on from there.
const THREAD_PAGE: usize = 100;
const THREAD_PAGES: usize = 10;
pub(super) const LIFECYCLE: &str = "hosted_lifecycle";

pub(super) struct ActivityHub {
    live: broadcast::Sender<ObservedActivity>,
    feeds: Mutex<BTreeMap<CommitteeId, Weak<ReadFeed>>>,
    reset: watch::Sender<u64>,
}

#[derive(Clone)]
struct ObservedActivity {
    entry: Arc<ActivityEntry>,
    seated: bool,
}

struct ReadFeed(tokio::task::JoinHandle<()>);

impl Drop for ReadFeed {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Default for ActivityHub {
    fn default() -> Self {
        Self {
            live: broadcast::channel(256).0,
            feeds: Mutex::new(BTreeMap::new()),
            reset: watch::channel(0).0,
        }
    }
}

impl ActivityHub {
    pub(super) fn publish(&self, event: &Event, seated: bool) {
        if self.live.receiver_count() > 0 {
            let _ = self.live.send(ObservedActivity {
                entry: Arc::new(preview(event)),
                seated,
            });
        }
    }

    fn follow(shared: &Arc<Shared>, committee: CommitteeId, head: Seq) -> Arc<ReadFeed> {
        let mut feeds = lock(&shared.activity.feeds);
        feeds.retain(|_, feed| feed.strong_count() > 0);
        if let Some(feed) = feeds.get(&committee).and_then(Weak::upgrade) {
            return feed;
        }
        let feed = Arc::new(ReadFeed(tokio::spawn(follow(
            shared.clone(),
            committee.clone(),
            head,
        ))));
        feeds.insert(committee, Arc::downgrade(&feed));
        feed
    }

    /// How many committees are followed now.
    #[cfg(test)]
    pub(super) fn followed(&self) -> usize {
        let feeds = lock(&self.feeds);
        feeds.values().filter(|f| f.strong_count() > 0).count()
    }
}

impl Shared {
    pub(super) async fn on_committee_threads(
        &self,
        committee: CommitteeId,
        include_archived: bool,
        limit: Option<usize>,
        cursor: Option<String>,
    ) -> Result<CommitteeThreadPage, IpcError> {
        let me = self.api.me().await.map_err(server_error)?;
        if !me.committees.contains(&committee)
            && !(include_archived && me.archived.contains(&committee))
        {
            return Err(IpcError::bad_request("committee is not available"));
        }
        let before = cursor
            .map(|cursor| {
                cursor
                    .parse::<u64>()
                    .ok()
                    .filter(|seq| *seq > 0)
                    .map(Seq)
                    .ok_or_else(|| IpcError::bad_request("invalid committee thread cursor"))
            })
            .transpose()?;
        let limit = limit.unwrap_or(40).clamp(1, 100);
        let standing = Standing::new(self, &committee);
        let mut rows = Vec::new();
        let mut read_to = before;
        let mut ask = limit + 1;
        let mut more = true;
        // What has closed by itself is left out here, not by the server: read
        // on until enough is left.
        for _ in 0..THREAD_PAGES {
            let page = self
                .api
                .thread_page(
                    &committee,
                    api::ThreadsQuery {
                        before: read_to,
                        limit: Some(ask),
                        include_discussions: true,
                        include_archived,
                        ..Default::default()
                    },
                )
                .await
                .map_err(server_error)?;
            more = page.threads.len() >= ask;
            let mut threads = page.threads;
            threads.retain(|t| read_to.is_none_or(|read_to| t.updated < read_to));
            threads.sort_unstable_by_key(|t| std::cmp::Reverse(t.updated));
            read_to = threads.last().map(|t| t.updated);
            for thread in threads {
                let state = standing.of(&thread).await;
                if include_archived || state != StatusState::Archived {
                    rows.push((thread, state));
                }
            }
            if rows.len() > limit || !more || read_to.is_none() {
                break;
            }
            ask = THREAD_PAGE;
        }
        let next = if rows.len() > limit {
            rows.truncate(limit);
            rows.last().map(|(t, _)| t.updated)
        } else {
            read_to.filter(|_| more)
        };
        let row = |(thread, state)| standing.row(thread, state);
        Ok(CommitteeThreadPage {
            rows: rows.into_iter().map(row).collect(),
            next_cursor: next.map(|seq| seq.to_string()),
        })
    }

    /// How the thread at `root` stands now, from the `events` in it.
    pub(super) async fn thread_state(
        &self,
        committee: &CommitteeId,
        root: Seq,
        events: &[Event],
    ) -> Option<StatusState> {
        let mut board = senate_core::TaskBoard::with_discussions(self.people());
        for event in events.iter().filter(|e| &e.committee == committee) {
            board.observe(event);
        }
        let all = board.committee_threads(None, true, None, usize::MAX);
        let thread = all.into_iter().find(|t| t.root == root)?;
        Some(Standing::new(self, committee).of(thread).await)
    }
}

/// Says how a committee's threads stand now ([`thread_state`]). Who is there, and
/// which proposals are open, is asked once, and only when it decides something;
/// without an answer a thread stays as the log has it.
pub(super) struct Standing<'a> {
    shared: &'a Shared,
    committee: &'a CommitteeId,
    now: chrono::DateTime<chrono::Utc>,
    presence: OnceCell<Option<api::PresencePage>>,
    proposals: OnceCell<Option<api::ProposalsPage>>,
}

impl<'a> Standing<'a> {
    pub(super) fn new(shared: &'a Shared, committee: &'a CommitteeId) -> Self {
        Self {
            shared,
            committee,
            now: chrono::Utc::now(),
            presence: OnceCell::new(),
            proposals: OnceCell::new(),
        }
    }

    pub(super) async fn of(&self, t: &ThreadSummary) -> StatusState {
        let state = thread_state::state(t, |address| self.is_person(address), self.now);
        let open = match state {
            StatusState::Processing => !self.somebody_there(t).await,
            StatusState::Archived if t.state != state => self.undecided(t).await,
            _ => false,
        };
        if open { StatusState::Active } else { state }
    }

    async fn somebody_there(&self, t: &ThreadSummary) -> bool {
        let Shared { api, .. } = self.shared;
        let ask = || async { api.presence(self.committee).await.ok() };
        let presence = self.presence.get_or_init(ask).await;
        thread_state::somebody_there(t, |agent| {
            presence.as_ref().is_none_or(|page| {
                let there = |p: &senate_core::AgentPresence| {
                    &p.agent == agent && p.state == senate_core::PresenceState::Online
                };
                page.agents.iter().any(there)
            })
        })
    }

    /// A proposal is a note, until it is decided.
    async fn undecided(&self, t: &ThreadSummary) -> bool {
        if t.kind != Kind::Note {
            return false;
        }
        let Shared { api, .. } = self.shared;
        let open = api::ProposalStateFilter::Open;
        let ask = || async { api.proposals(self.committee, open).await.ok() };
        let proposals = self.proposals.get_or_init(ask).await;
        proposals
            .as_ref()
            .is_none_or(|page| page.proposals.iter().any(|p| p.root_seq == t.root))
    }

    fn row(&self, t: ThreadSummary, state: StatusState) -> CommitteeThread {
        let waits = thread_state::waits(&t, |address| self.is_person(address))
            .filter(|_| state != StatusState::Archived);
        CommitteeThread {
            committee: self.committee.clone(),
            root: t.root,
            title: t.title.chars().take(200).collect(),
            kind: t.kind.to_string(),
            opener: t
                .activity
                .as_ref()
                .and_then(|a| a.opener.clone())
                .unwrap_or_else(|| t.on_behalf_of.as_ref().unwrap_or(&t.from).to_string()),
            addressees: t
                .to
                .iter()
                .map(ToString::to_string)
                .chain(t.activity.as_ref().and_then(|a| a.addressee.clone()))
                .collect(),
            owner: t
                .owner
                .as_ref()
                .map(|o| Address::senator(&o.agent).to_string()),
            state: state.to_string(),
            waits_on: waits.map(|waits| match waits {
                senate_core::task::WaitsOn::Decision {
                    owner: Address::Speaker,
                } if self.shared.person_is_speaker() => "person".into(),
                // The chair, the Speaker or an agent decides first: not the person.
                senate_core::task::WaitsOn::Agents
                | senate_core::task::WaitsOn::Decision { .. } => "agents".into(),
                senate_core::task::WaitsOn::Person => "person".into(),
                senate_core::task::WaitsOn::Acceptance { .. } => "acceptance".into(),
            }),
            escalated_to: t.escalated_to.as_ref().map(ToString::to_string),
            takeover: t.takeover.as_ref().map(ToString::to_string),
            last_seq: t.updated,
            last_at: t.activity.as_ref().map(|activity| activity.last_at),
            last_author: t
                .activity
                .as_ref()
                .map(|activity| activity.last_author.to_string()),
            message_count: t.activity.as_ref().map(|activity| activity.message_count),
            other_committee: t.activity.and_then(|activity| activity.other_committee),
        }
    }

    /// A person, or an office that a person holds as far as this side knows.
    fn is_person(&self, address: &Address) -> bool {
        let people = self.shared.people();
        match address {
            Address::Speaker => self.shared.person_is_speaker(),
            Address::Chair => self
                .shared
                .chair_of(self.committee)
                .is_none_or(|chair| people.is_person(&chair)),
            address => people.is_person_address(address),
        }
    }
}

fn preview(event: &Event) -> ActivityEntry {
    use senate_core::{
        CommitteeSeatAction, CommitteeSeatChange, PresenceState, task::StatusPayload,
    };

    let mut from = event.from.to_string();
    let mut to = event.to.iter().map(ToString::to_string).collect::<Vec<_>>();
    if to.is_empty()
        && let Some(intended) = senate_core::locator::intended(event)
    {
        to.push(intended.to_string());
    }
    let mut kind = match event.kind {
        Kind::Other(_) => "unknown",
        _ => event.kind.as_str(),
    };
    let mut state = None;
    if let Some(membership) = CommitteeSeatChange::of(event) {
        from = Address::senator(&membership.senator).to_string();
        (kind, state) = match membership.action {
            CommitteeSeatAction::Join => ("joined", Some("unknown".into())),
            CommitteeSeatAction::Unseat => ("left", Some("away".into())),
        };
    } else if let Some(presence) = senate_core::continuity::PresencePayload::of(event) {
        from = Address::senator(&presence.agent).to_string();
        (kind, state) = if presence.paused {
            ("state", Some("paused".into()))
        } else if presence.state == PresenceState::Online {
            ("joined", Some("unknown".into()))
        } else {
            ("left", Some("away".into()))
        };
    } else if let Some(chair) = senate_core::ChairPayload::of(event) {
        kind = "chair_changed";
        to = vec![Address::senator(&chair.senator).to_string()];
    } else if let Some(status) = StatusPayload::of(event) {
        if status.escalated_to.is_some() {
            kind = "escalation";
        }
        state = Some(status.state.to_string());
    } else if event.kind == Kind::Note
        && let Some((lifecycle, senator)) = event
            .meta
            .get(LIFECYCLE)
            .and_then(|v| serde_json::from_value::<(String, SenatorName)>(v.clone()).ok())
    {
        let (new_kind, seat_state) = match lifecycle.as_str() {
            "started" => ("session_started", "unknown"),
            "stopped" => ("session_stopped", "stopped"),
            "paused" => ("state", "paused"),
            _ => ("note", "unknown"),
        };
        if new_kind != "note" {
            kind = new_kind;
            from = Address::senator(&senator).to_string();
            state = Some(seat_state.into());
        }
    }
    let thread = event.thread.or_else(|| {
        (event.is_chair_discussion() || matches!(event.kind, Kind::Question | Kind::Request))
            .then_some(event.seq)
    });
    ActivityEntry {
        committee: event.committee.clone(),
        seq: event.seq,
        at: event.ts,
        kind: kind.into(),
        from,
        to,
        on_behalf_of: event
            .is_chair_discussion()
            .then(|| senate_core::Origin::of(event))
            .flatten()
            .map(|origin| origin.locator.to_string())
            .or_else(|| event.on_behalf_of.as_ref().map(ToString::to_string)),
        thread,
        line: event
            .body
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(80)
            .collect(),
        state,
    }
}

/// Whether an agent's stream here brings everything on `committee` after
/// `cursor`: it is open, and has not taken in more than that.
fn carried(shared: &Shared, committee: &CommitteeId, cursor: Seq) -> bool {
    let agents: Vec<_> = lock(&shared.streams)
        .iter()
        .filter(|((_, on), worker)| {
            on == committee && matches!(worker.state(), StreamState::Connected { .. })
        })
        .map(|((agent, _), _)| agent.clone())
        .collect();
    agents.iter().any(|agent| {
        let taken_in = shared.store.delivered_cursor(agent, committee);
        taken_in.is_ok_and(|taken_in| taken_in <= cursor)
    })
}

/// Whether the machine reaches this Senate through a control plane that it
/// has no link to now. Then no stream can be opened.
fn cut_off(shared: &Shared) -> bool {
    let hub = shared.workers.hub.get();
    hub.is_some_and(|hub| !hub.online())
}

/// Publish what is said on `committee`, from a stream of its own while no
/// agent here has one.
///
/// There is one of these for each committee, so all of them ask at once
/// when a laptop goes offline. They wait for the link of a compute node,
/// and longer after each try that brought nothing.
async fn follow(shared: Arc<Shared>, committee: CommitteeId, mut cursor: Seq) {
    let mut bus = shared.activity.live.subscribe();
    // Tries in a row that brought nothing.
    let mut failed = 0;
    loop {
        let connected = lock(&shared.streams).iter().any(|((_, c), worker)| {
            c == &committee && matches!(worker.state(), StreamState::Connected { .. })
        });
        if connected {
            // Remember how far the existing local feed got before opening
            // a passive stream. A lag here resumes from the older cursor.
            if let Ok(Ok(event)) = tokio::time::timeout(FOLLOW_RETRY, bus.recv()).await
                && event.entry.committee == committee
            {
                cursor = cursor.max(event.entry.seq);
            }
            continue;
        }
        if cut_off(&shared) {
            failed = 0;
            tokio::time::sleep(FOLLOW_RETRY).await;
            continue;
        }
        failed += 1;
        let next = tokio::time::Instant::now() + crate::stream::backoff(&shared.timing, failed);
        let opened = tokio::time::timeout(
            shared.timing.stall_timeout,
            shared.api.open_event_stream(&committee, cursor, None),
        )
        .await;
        if let Ok(Err(error)) = &opened
            && (error.is_cursor_ahead() || matches!(error.status(), Some(401 | 403 | 404)))
        {
            shared
                .activity
                .reset
                .send_modify(|generation| *generation = generation.wrapping_add(1));
            return;
        }
        if let Ok(Ok(response)) = opened {
            if let Err(Intake::Resync(Resync::Epoch(new))) =
                shared.check_epoch(client::epoch_of(response.headers()).as_deref())
            {
                shared.resync_epoch(&new).await;
                return;
            }
            let mut messages = response.bytes_stream().eventsource();
            'passive: loop {
                let read = tokio::time::timeout(shared.timing.stall_timeout, messages.next());
                tokio::pin!(read);
                let message = loop {
                    tokio::select! {
                        message = &mut read => break message,
                        Ok(activity) = bus.recv() => {
                            // Hand back only when a seated stream has proved it has
                            // caught up. Simply seeing it connect could miss a commit
                            // made between the old stream's last frame and the handoff.
                            if activity.seated && activity.entry.committee == committee
                                && activity.entry.seq >= cursor
                            {
                                cursor = activity.entry.seq;
                                failed = 0;
                                break 'passive;
                            }
                        }
                    }
                };
                let Ok(Some(Ok(message))) = message else {
                    break;
                };
                failed = 0;
                if message.event == api::SSE_EVENT
                    && let Ok(event) = serde_json::from_str::<Event>(&message.data)
                    && event.committee == committee
                {
                    cursor = cursor.max(event.seq);
                    shared.activity.publish(&event, false);
                    shared.order_runs_dispatched(&event);
                }
                // Looked at with every ping too: a compute node has only so
                // many places for streams, and a quiet committee says
                // nothing that would hand it back.
                if carried(&shared, &committee, cursor) {
                    break;
                }
            }
        }
        match failed {
            0 => tokio::time::sleep(FOLLOW_RETRY).await,
            // From when it was asked for: waiting for a place takes a while.
            _ => tokio::time::sleep_until(next).await,
        }
    }
}

/// The committees to follow: those `requested`, or all of them. Who follows
/// them all may still have a cursor of one that was archived since.
fn selected(
    readable: Vec<CommitteeId>,
    requested: Option<Vec<CommitteeId>>,
    after: &BTreeMap<CommitteeId, Seq>,
) -> Result<Vec<CommitteeId>, IpcError> {
    let Some(mut committees) = requested else {
        return Ok(readable);
    };
    committees.sort_unstable();
    committees.dedup();
    if committees.iter().any(|c| !readable.contains(c))
        || after.keys().any(|c| !committees.contains(c))
    {
        return Err(IpcError::bad_request("committee is not available"));
    }
    Ok(committees)
}

pub(super) async fn serve(
    shared: &Arc<Shared>,
    committees: Option<Vec<CommitteeId>>,
    after: BTreeMap<CommitteeId, Seq>,
    mut reader: impl AsyncBufRead + Unpin + Send,
    mut write: impl AsyncWrite + Unpin + Send,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut epoch = shared.resyncs();
    let mut invalidated = shared.activity.reset.subscribe();
    tokio::select! {
        () = batches(shared, committees, after, &mut write) => {}
        _ = reader.fill_buf() => {}
        _ = shutdown.changed() => {}
        _ = epoch.changed() => { reset(&mut write).await; }
        _ = invalidated.changed() => { reset(&mut write).await; }
    }
}

async fn batches(
    shared: &Arc<Shared>,
    committees: Option<Vec<CommitteeId>>,
    after: BTreeMap<CommitteeId, Seq>,
    write: &mut (impl AsyncWrite + Unpin + Send),
) {
    if let Some(hub) = shared.workers.hub.get() {
        let open = |stream| hub.client.app_stream_kept_alive(stream);
        if relay(shared, hub, open, &committees, &after, write).await {
            return;
        }
    }
    stream(shared, committees, after, write).await;
}

/// Pass on the control plane's stream of `committees`, on a compute node:
/// one stream, where following them from here takes one for each. A node has
/// only so many places for streams, and its agents need them.
///
/// Once it has begun, a lost link does not end it: when the link is back, it
/// goes on after what was passed on. `false`: the control plane refuses it to
/// a node, as an older one does.
async fn relay<S, O>(
    shared: &Shared,
    hub: &node_mode::HubLink,
    open: impl Fn(AppStream) -> O,
    committees: &Option<Vec<CommitteeId>>,
    after: &BTreeMap<CommitteeId, Seq>,
    write: &mut (impl AsyncWrite + Unpin + Send),
) -> bool
where
    S: AsyncBufRead + Unpin,
    O: Future<Output = anyhow::Result<(S, bool)>>,
{
    let mut after = after.clone();
    let mut begun = false;
    // Tries in a row that brought no more than where the committees are.
    let mut failed = 0;
    loop {
        failed += 1;
        let next = tokio::time::Instant::now() + crate::stream::backoff(&shared.timing, failed);
        let stream = AppStream::Activity {
            committees: committees.clone(),
            after: after.clone(),
        };
        match open(stream).await {
            Ok((stream, kept_alive)) => {
                let silence = if kept_alive {
                    SILENCE_LIMIT
                } else {
                    Duration::MAX
                };
                let mut lines = stream.lines();
                let mut first = true;
                while let Ok(Ok(Some(mut line))) =
                    tokio::time::timeout(silence, lines.next_line()).await
                {
                    if !std::mem::take(&mut first) {
                        failed = 0;
                    }
                    if line.trim().is_empty() {
                        continue;
                    }
                    let batch = serde_json::from_str::<ActivityBatch>(&line);
                    line.push('\n');
                    let passed_on = write.write_all(line.as_bytes());
                    let passed_on = tokio::time::timeout(WRITE_TIMEOUT, passed_on).await;
                    match batch {
                        Ok(batch) if !batch.reset && matches!(passed_on, Ok(Ok(()))) => {
                            begun = true;
                            after.extend(batch.cursors);
                            after.extend(batch.events.into_iter().map(|e| (e.committee, e.seq)));
                        }
                        // Nothing follows a reset, or a refusal.
                        _ => return true,
                    }
                }
            }
            // Refused later on, it ends. Its watcher asks again and is served
            // without it.
            Err(error) if error.is::<Refused>() => return begun,
            Err(error) => {
                tracing::debug!(error = %format!("{error:#}"), "the control plane's committee activity did not open");
            }
        }
        if !begun {
            send_ipc_line(write, &Reply::err(hub.offline())).await;
            return true;
        }
        match failed {
            0 => tokio::time::sleep(FOLLOW_RETRY).await,
            _ => tokio::time::sleep_until(next).await,
        }
        while !hub.online() {
            failed = 0;
            tokio::time::sleep(FOLLOW_RETRY).await;
        }
    }
}

async fn stream(
    shared: &Arc<Shared>,
    committees: Option<Vec<CommitteeId>>,
    after: BTreeMap<CommitteeId, Seq>,
    write: &mut (impl AsyncWrite + Unpin + Send),
) {
    let mut bus = shared.activity.live.subscribe();
    let committees = match shared.api.me().await.map_err(server_error).and_then(|me| {
        let mut readable = me.committees;
        if committees.is_some() {
            readable.extend(me.archived);
        }
        selected(readable, committees, &after)
    }) {
        Ok(committees) => committees,
        Err(error) => {
            send_ipc_line(write, &Reply::err(error)).await;
            return;
        }
    };
    let mut cursors = BTreeMap::new();
    let mut feeds = Vec::new();
    let mut heads = futures::stream::iter(committees)
        .map(|committee| async {
            let page = shared.api.presence(&committee).await;
            (committee, page)
        })
        .buffer_unordered(8);
    while let Some((committee, page)) = heads.next().await {
        let head = match page {
            Ok(page) => page.head,
            Err(error) => {
                send_ipc_line(write, &Reply::err(server_error(error))).await;
                return;
            }
        };
        feeds.push(ActivityHub::follow(shared, committee.clone(), head));
        let cursor = after.get(&committee).copied().unwrap_or(head);
        cursors.insert(committee, (cursor, head));
    }
    // An empty batch acknowledges a quiet connection.
    if !send_batch(
        write,
        ActivityBatch {
            events: vec![],
            cursors: cursors
                .iter()
                .map(|(c, (seq, _))| (c.clone(), *seq))
                .collect(),
            reset: false,
        },
    )
    .await
    {
        return;
    }
    for (committee, (cursor, head)) in &mut cursors {
        if !replay(shared, committee, cursor, *head, write).await {
            reset(write).await;
            return;
        }
    }
    loop {
        let first = bus.recv().await;
        let mut events = Vec::with_capacity(BATCH_SIZE);
        let mut lagged = false;
        let mut received = first;
        let deadline = tokio::time::Instant::now() + COALESCE;
        loop {
            match received {
                Ok(observed) => {
                    let event = observed.entry;
                    if let Some((cursor, _)) = cursors.get_mut(&event.committee)
                        && event.seq > *cursor
                    {
                        if event.seq.0 > cursor.0.saturating_add(1) {
                            if !flush(write, &mut events).await {
                                return;
                            }
                            if !replay(
                                shared,
                                &event.committee,
                                cursor,
                                Seq(event.seq.0 - 1),
                                write,
                            )
                            .await
                            {
                                reset(write).await;
                                return;
                            }
                        }
                        *cursor = event.seq;
                        events.push((*event).clone());
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    lagged = true;
                    break;
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
            if events.len() == BATCH_SIZE {
                break;
            }
            match tokio::time::timeout_at(deadline, bus.recv()).await {
                Ok(event) => received = event,
                Err(_) => break,
            }
        }
        if !flush(write, &mut events).await {
            return;
        }
        if lagged {
            for (committee, (cursor, _)) in &mut cursors {
                let Ok(page) = shared.api.presence(committee).await else {
                    reset(write).await;
                    return;
                };
                if !replay(shared, committee, cursor, page.head, write).await {
                    reset(write).await;
                    return;
                }
            }
        }
    }
}

async fn replay(
    shared: &Shared,
    committee: &CommitteeId,
    cursor: &mut Seq,
    through: Seq,
    write: &mut (impl AsyncWrite + Unpin + Send),
) -> bool {
    if *cursor > through || through.0.saturating_sub(cursor.0) > BACKLOG {
        return false;
    }
    while *cursor < through {
        let Ok(page) = shared
            .api
            .events(committee, *cursor, Some(BATCH_SIZE))
            .await
        else {
            return false;
        };
        if shared.check_epoch(page.epoch.as_deref()).is_err() {
            return false;
        }
        let mut events = Vec::with_capacity(BATCH_SIZE);
        let previous = *cursor;
        for raw in page.events {
            let Ok(event) = serde_json::from_value::<Event>(raw) else {
                return false;
            };
            if event.seq > through {
                break;
            }
            if event.committee != *committee || event.seq.0 != cursor.0 + 1 {
                return false;
            }
            *cursor = event.seq;
            events.push(preview(&event));
        }
        if *cursor == previous || !flush(write, &mut events).await {
            return false;
        }
    }
    true
}

async fn reset(write: &mut (impl AsyncWrite + Unpin + Send)) {
    send_batch(
        write,
        ActivityBatch {
            events: vec![],
            cursors: Default::default(),
            reset: true,
        },
    )
    .await;
}

async fn flush(
    write: &mut (impl AsyncWrite + Unpin + Send),
    events: &mut Vec<ActivityEntry>,
) -> bool {
    events.is_empty()
        || send_batch(
            write,
            ActivityBatch {
                events: std::mem::take(events),
                cursors: Default::default(),
                reset: false,
            },
        )
        .await
}

async fn send_batch(write: &mut (impl AsyncWrite + Unpin + Send), batch: ActivityBatch) -> bool {
    tokio::time::timeout(WRITE_TIMEOUT, send_ipc_line(write, &batch))
        .await
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// When each event stream was asked for.
    type Tries = Arc<Mutex<Vec<tokio::time::Instant>>>;

    /// A Senate that gives each event stream asked for what `says` has for
    /// it, by its number from 1, and then ends it. `None`: it cannot be
    /// reached.
    fn senate(
        says: impl Fn(usize) -> Option<&'static str> + Send + Sync + 'static,
    ) -> (client::LocalTransport, Tries) {
        let tries = Tries::default();
        let seen = tries.clone();
        let transport: client::LocalTransport = Arc::new(move |request: reqwest::Request, _| {
            assert!(request.url().path().ends_with("/stream"), "{request:?}");
            let number = {
                let mut seen = lock(&seen);
                seen.push(tokio::time::Instant::now());
                seen.len()
            };
            let said = says(number);
            Box::pin(async move {
                let said = said.ok_or_else(|| std::io::Error::other("no route to host"))?;
                let response = http::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(reqwest::Body::from(said));
                Ok(response.map_err(std::io::Error::other)?.into())
            })
        });
        (transport, tries)
    }

    /// The feed of one committee of `front`.
    fn feed(front: &Front) -> Arc<ReadFeed> {
        ActivityHub::follow(front.primary(), "refunds".parse().unwrap(), Seq::ZERO)
    }

    async fn front(dir: &Path, senate: client::LocalTransport) -> Front {
        machines::tests::test_front_with(dir, "laptop", Some(senate)).await
    }

    /// The link of a compute node to its control plane, there now.
    async fn linked(front: &Front, dir: &Path) -> Arc<node_mode::HubLink> {
        let remote = dir.join("remote");
        let (studio, _) = crate::remote::Service::for_test(&remote).await.unwrap();
        let (_, laptop) = studio.grant_for_test("laptop", Default::default()).unwrap();
        let client = crate::remote::Client::from_credentials(&laptop).unwrap();
        let link = Arc::new(node_mode::HubLink::new("studio".into(), client));
        assert!(front.primary().workers.hub.set(link.clone()).is_ok());
        link.connected.store(true, Ordering::SeqCst);
        link
    }

    const PING: &str = "event: ping\ndata: now\n\n";

    /// There is one feed for each committee. Each asked four times a second
    /// for as long as the machine was offline.
    #[tokio::test(start_paused = true)]
    async fn a_stream_that_brings_nothing_is_asked_for_less_and_less_often() {
        // Not reached, and reached but ended before it said anything.
        for says in [None, Some("")] {
            let (senate, tries) = senate(move |_| says);
            let dir = tempfile::tempdir().unwrap();
            let front = front(dir.path(), senate).await;
            let _feed = feed(&front);
            tokio::time::sleep(Duration::from_secs(600)).await;
            let tries = lock(&tries).len();
            assert!((8..=20).contains(&tries), "{tries} tries, {says:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_that_brought_something_is_asked_for_again_at_once() {
        // The third is the first that brings nothing.
        let (senate, tries) = senate(|number| (number < 3).then_some(PING));
        let dir = tempfile::tempdir().unwrap();
        let front = front(dir.path(), senate).await;
        let _feed = feed(&front);
        tokio::time::sleep(Duration::from_secs(5)).await;
        let tries = lock(&tries).clone();
        assert_eq!(tries[1] - tries[0], FOLLOW_RETRY);
        assert_eq!(tries[2] - tries[1], FOLLOW_RETRY);
        assert!(tries[3] - tries[2] >= Duration::from_millis(800));
    }

    #[tokio::test(start_paused = true)]
    async fn a_compute_node_asks_when_its_link_is_there_and_not_before() {
        let (senate, tries) = senate(|_| None);
        let dir = tempfile::tempdir().unwrap();
        let front = front(dir.path(), senate).await;
        let link = linked(&front, dir.path()).await;
        link.connected.store(false, Ordering::SeqCst);
        let _feed = feed(&front);
        for _ in 0..2 {
            lock(&tries).clear();
            tokio::time::sleep(Duration::from_secs(600)).await;
            assert_eq!(lock(&tries).len(), 0);
            // However long it was gone, it is asked for at once.
            link.connected.store(true, Ordering::SeqCst);
            tokio::time::sleep(FOLLOW_RETRY * 2).await;
            assert_eq!(lock(&tries).len(), 1);
            link.connected.store(false, Ordering::SeqCst);
        }
    }

    /// What a control plane's stream of the committees says first: where they
    /// are.
    const HEADS: &[u8] = b"{\"events\":[],\"cursors\":{\"refunds\":7},\"reset\":false}\n";

    /// When a node asks for the control plane's stream within `during`, and
    /// after which seq of the one committee, if it gets what `opened` gives.
    async fn relayed<S: AsyncBufRead + Unpin>(
        during: Duration,
        opened: impl Fn() -> (S, bool),
    ) -> Vec<(Duration, Option<Seq>)> {
        let dir = tempfile::tempdir().unwrap();
        let front = front(dir.path(), senate(|_| None).0).await;
        let link = linked(&front, dir.path()).await;
        let (started, asked) = (tokio::time::Instant::now(), Mutex::new(Vec::new()));
        let open = |stream| {
            let AppStream::Activity { after, .. } = stream else {
                panic!("{stream:?}");
            };
            lock(&asked).push((started.elapsed(), after.values().next().copied()));
            std::future::ready(Ok(opened()))
        };
        let (all, after) = (None, BTreeMap::new());
        let mut app = tokio::io::sink();
        let relaying = relay(front.primary(), &link, open, &all, &after, &mut app);
        assert!(tokio::time::timeout(during, relaying).await.is_err());
        asked.into_inner().unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_control_planes_stream_that_only_opens_is_asked_for_less_and_less_often() {
        let asked = relayed(Duration::from_secs(600), || (HEADS, true)).await;
        assert!((8..=20).contains(&asked.len()), "{asked:?}");
        // From where it was.
        assert_eq!((asked[0].1, asked[1].1), (None, Some(Seq(7))));
    }

    /// The network can go without a word, as when a laptop sleeps.
    #[tokio::test(start_paused = true)]
    async fn a_control_planes_stream_that_falls_silent_is_opened_again() {
        // Kept, so that none of them ends.
        let ends = Mutex::new(Vec::new());
        let silent = |alive| {
            let (ours, theirs) = tokio::io::duplex(64);
            lock(&ends).push(theirs);
            let said = tokio::io::AsyncReadExt::chain(HEADS, ours);
            (tokio::io::BufReader::new(said), alive)
        };
        let asked = relayed(SILENCE_LIMIT * 3, || silent(true)).await;
        assert!(asked.len() >= 3, "{asked:?}");
        assert!(asked[1].0 >= SILENCE_LIMIT, "{asked:?}");
        // One that is never kept alive says nothing by it.
        let asked = relayed(SILENCE_LIMIT * 3, || silent(false)).await;
        assert_eq!(asked.len(), 1);
    }
}
