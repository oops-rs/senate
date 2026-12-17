//! Person-only IPC over the local daemon socket.

use super::*;
use crate::ipc::{TimelineDirection, TimelineReply, TimelineUpdate};
use crate::timeline::{self, SidebarTranscript, Transcript};
use chrono::{DateTime, Utc};
use tokio::io::{AsyncBufRead, AsyncReadExt, AsyncWrite};
use tokio::time::Instant;

const ACTIVE_POLL: Duration = Duration::from_millis(100);
const IDLE_POLL: Duration = Duration::from_secs(1);
const ACTIVITY_GRACE: Duration = Duration::from_secs(2);
/// Quiet time after which a Watch releases an agy follow's live cache.
/// The next change then rebuilds it from the history.
const RELEASE_AFTER: Duration = Duration::from_secs(300);

fn poll_interval(working: bool, since_activity: Duration) -> Duration {
    if working || since_activity < ACTIVITY_GRACE {
        ACTIVE_POLL
    } else {
        IDLE_POLL
    }
}

impl Shared {
    pub(super) fn timeline_session(&self, id: &str) -> Result<Session, IpcError> {
        self.store
            .session(id)
            .map_err(internal)?
            .filter(|_| !self.hosts.unpublished(id))
            .ok_or_else(|| IpcError::new(codes::NO_SESSION, "no registered session with that ID"))
    }

    pub(super) fn session_working(&self, session: &Session) -> bool {
        session.is_live() && lock(&self.working_sessions).contains_key(&session.session_id)
    }

    // Hook timestamps are sufficient for local sessions. Hosted sessions
    // can additionally report PTY output.
    fn timeline_working(&self, session: &Session) -> bool {
        if !session.is_live() {
            return false;
        }
        let facts = self
            .store
            .session_host(&session.session_id)
            .ok()
            .flatten()
            .and_then(|id| crate::host::facts(&Paths::new(&self.home), &id).ok());
        self.session_attention(session, None, facts.as_ref())
            .is_ok_and(|(e, _, _)| matches!(e, evidence::Evidence::Working(_)))
    }

    fn timeline_viewed(&self, session: &Session, at: i64) -> Result<(), StoreError> {
        let history = self.store.attention_history(session)?;
        self.store.viewed_through(session, at)?;
        let completion = history.completed_at.max(
            history
                .hook
                .and_then(|(kind, t)| (kind == Hook::Stopped).then_some(t)),
        );
        if completion.is_some_and(|t| t <= at && history.read_at.is_none_or(|read| read < t)) {
            self.publish(WatchEvent::Sessions);
        }
        Ok(())
    }

    pub(super) fn no_longer_working(&self, id: &str) {
        if lock(&self.working_sessions).remove(id).is_some() {
            self.publish(WatchEvent::Sessions);
        }
    }

    /// Only called by the person-authorized sessions request. Run one
    /// blocking task for the whole list and prune entries for missing rows.
    pub(super) async fn sidebar_transcripts<'a>(
        &self,
        sessions: impl Iterator<Item = &'a Session>,
    ) -> HashMap<String, SidebarTranscript> {
        let visible: Vec<_> = sessions
            .filter_map(|session| {
                Some((
                    session.session_id.clone(),
                    session.runtime,
                    timeline::path(session)?,
                ))
            })
            .collect();
        let mut cache = self.session_titles.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || cache.refresh(visible))
            .await
            .unwrap_or_default()
    }

    pub(super) async fn on_timeline(
        &self,
        session_id: String,
        direction: TimelineDirection,
        cursor: Option<u64>,
        limit: Option<usize>,
    ) -> Result<TimelineReply, IpcError> {
        if direction != TimelineDirection::Tail && cursor.is_none() {
            return Err(IpcError::bad_request(
                "before and after require a timeline cursor",
            ));
        }
        let session = self.timeline_session(&session_id)?;
        let read_at = Utc::now().timestamp_millis();
        let runtime = session.runtime;
        let path = timeline::path(&session);
        #[cfg(feature = "transcript-content")]
        let view = Some((self.home.clone(), session.clone()));
        #[cfg(not(feature = "transcript-content"))]
        let view: Option<(PathBuf, Session)> = None;
        let limit = limit.unwrap_or(60).clamp(1, 300);
        let person = self.person().to_string();
        let (page, unavailable_reason) = tokio::task::spawn_blocking(move || {
            let Some(path) = path else {
                return Ok((None, None));
            };
            let view = view
                .as_ref()
                .map(|(home, session)| (home.as_path(), session));
            if runtime == Runtime::Agy {
                // agy has no Timeline without transcript content.
                if view.is_none() {
                    return Ok((None, None));
                }
                return Ok(
                    match timeline::agy::page_for(&path, direction, cursor, limit, Some(&person)) {
                        Ok(page) => (Some(page), None),
                        Err(error) => (None, error.reason()),
                    },
                );
            }
            let Ok(mut transcript) = Transcript::open(path, runtime) else {
                return Ok((None, None));
            };
            #[cfg(feature = "transcript-content")]
            if let Some((home, session)) = view {
                transcript.enable_content(home, session, true);
            }
            #[cfg(not(feature = "transcript-content"))]
            if transcript.content_driven() {
                return Ok((None, None));
            }
            transcript
                .page_for(direction, cursor, limit, Some(&person))
                .map(|page| (Some(page), None))
        })
        .await
        .map_err(IpcError::internal)?
        .map_err(IpcError::internal)?;
        let available = page.is_some();
        let page = page.unwrap_or_default();
        if available && !page.has_newer && !page.items.is_empty() {
            self.timeline_viewed(&session, read_at).map_err(internal)?;
        }
        let working = self
            .timeline_session(&session_id)
            .is_ok_and(|session| self.timeline_working(&session));
        Ok(TimelineReply {
            session_id,
            runtime,
            available,
            unavailable_reason,
            working,
            first_seq: page.items.first().map(|item| item.seq),
            last_seq: page.items.last().map(|item| item.seq),
            has_older: page.has_older,
            has_newer: page.has_newer,
            items: page.items,
            turns: page.turns,
        })
    }
}

/// Ended rows keep their last recorded activity even when their file is gone.
pub(super) fn sidebar_metadata(
    session: &Session,
    host_started_at: Option<DateTime<Utc>>,
    transcript: Option<SidebarTranscript>,
) -> (DateTime<Utc>, Option<String>) {
    let last_activity =
        host_started_at.map_or(session.last_seen, |start| start.max(session.last_seen));
    match transcript {
        Some(SidebarTranscript { modified, title }) => (
            modified.map_or(last_activity, |time| time.max(last_activity)),
            title,
        ),
        None => (last_activity, None),
    }
}

pub(super) async fn serve(
    shared: &Shared,
    session_id: String,
    after: u64,
    mut reader: impl AsyncBufRead + Unpin + Send,
    mut write: impl AsyncWrite + Unpin + Send,
    mut shutdown: watch::Receiver<bool>,
) {
    tokio::select! {
        _ = stream(shared, &session_id, after, &mut write) => {},
        // A dedicated stream accepts no further input. A close also wakes
        // this branch while the client is idle or has stopped reading.
        _ = reader.read_u8() => {},
        _ = shutdown.changed() => {},
    }
}

/// A session's own record of its conversation, read as it grows: the
/// timeline the person is shown, and what the delivery check looks in for
/// a message it handed over ([`super::delivery_check`]).
pub(super) enum Source {
    Jsonl(Box<Transcript>),
    Agy(Box<timeline::agy::Watch>),
}

impl Source {
    pub(super) fn open(path: PathBuf, runtime: Runtime, after: u64) -> Result<Self, IpcError> {
        if runtime == Runtime::Agy {
            return timeline::agy::Watch::open(path, after)
                .map(Box::new)
                .map(Self::Agy)
                .map_err(|error| IpcError::bad_request(error.message()));
        }
        Transcript::open(path, runtime)
            .map(Box::new)
            .map(Self::Jsonl)
            .map_err(|_| IpcError::bad_request("the session has no readable timeline transcript"))
    }

    /// Read only through Agentamer.
    fn content_driven(&self) -> bool {
        match self {
            Self::Jsonl(reader) => reader.content_driven(),
            Self::Agy(_) => true,
        }
    }

    /// Release an idle agy follow's database connection and cache.
    pub(super) fn release(&self) {
        if let Self::Agy(watch) = self {
            watch.release();
        }
    }

    /// What was added since the last call; `None` when the record was
    /// replaced or cannot be read, and must be opened again.
    pub(super) fn updates(
        &mut self,
        path: &Path,
        runtime: Runtime,
        after: u64,
    ) -> Option<Vec<crate::ipc::TimelineItem>> {
        match self {
            Self::Agy(watch) if runtime == Runtime::Agy => watch.updates(path).ok(),
            Self::Agy(_) => None,
            Self::Jsonl(transcript) => {
                let end = transcript.refreshed_len(path, runtime).ok()??;
                transcript.updates(end, after).ok()
            }
        }
    }
}

/// A Watch's source and the registration its content reader is bound to.
fn watch_source(
    _home: &Path,
    session: &Session,
    path: PathBuf,
    after: u64,
) -> Result<(Source, Option<u64>), IpcError> {
    let mut source = Source::open(path, session.runtime, after)?;
    #[cfg(feature = "transcript-content")]
    let enabled = match &mut source {
        Source::Jsonl(reader) => {
            reader.enable_content(_home, session, true) || reader.content_driven()
        }
        Source::Agy(_) => true,
    };
    #[cfg(not(feature = "transcript-content"))]
    let enabled = match &mut source {
        Source::Jsonl(reader) if !reader.content_driven() => false,
        _ => {
            return Err(IpcError::bad_request(
                "the session has no readable timeline transcript",
            ));
        }
    };
    Ok((source, enabled.then_some(session.incarnation)))
}

async fn stream(
    shared: &Shared,
    id: &str,
    mut after: u64,
    write: &mut (impl AsyncWrite + Unpin + Send),
) {
    let start = async {
        let session = shared.timeline_session(id)?;
        let path = timeline::path(&session).ok_or_else(|| {
            IpcError::bad_request("the session has no readable timeline transcript")
        })?;
        let home = shared.home.clone();
        tokio::task::spawn_blocking(move || watch_source(&home, &session, path, after))
            .await
            .map_err(IpcError::internal)?
    };
    let (mut transcript, mut binding): (Source, Option<u64>) = match start.await {
        Ok(transcript) => transcript,
        Err(error) => {
            send_ipc_line(write, &Reply::err(error)).await;
            return;
        }
    };
    let mut previous_working = None;
    let mut last_change = Instant::now();
    let mut released = false;
    loop {
        let session = shared.timeline_session(id).ok();
        // Keep the native subscription's identity rules. A replacement
        // registration must not inherit the previous content cursor. A
        // source read only through Agentamer reopens for it instead, past
        // what was already sent.
        let mut reopen = None;
        if let Some(bound) = binding
            && let Some(session) = session.as_ref().filter(|s| s.incarnation != bound)
            && transcript.content_driven()
        {
            reopen = Some((shared.home.clone(), session.clone()));
        }
        let working = session
            .as_ref()
            .is_some_and(|session| shared.timeline_working(session));
        let read_at = Utc::now().timestamp_millis();
        let state = session
            .as_ref()
            .and_then(|session| Some((timeline::path(session)?, session.runtime)));
        let read = tokio::task::spawn_blocking(move || {
            let (path, runtime) = state?;
            if let Some((home, session)) = reopen {
                (transcript, binding) = watch_source(&home, &session, path.clone(), after).ok()?;
            }
            let items = transcript.updates(&path, runtime, after)?;
            Some((transcript, binding, items))
        })
        .await
        .ok()
        .flatten();
        let Some((next, bound, items)) = read else {
            send_ipc_line(
                write,
                &TimelineUpdate {
                    items: Vec::new(),
                    working,
                    reset: true,
                },
            )
            .await;
            return;
        };
        (transcript, binding) = (next, bound);
        after = items.iter().map(|item| item.seq).fold(after, u64::max);
        let sent = !items.is_empty() || previous_working != Some(working);
        if sent {
            last_change = Instant::now();
            released = false;
            if !send_ipc_line(
                write,
                &TimelineUpdate {
                    items,
                    working,
                    reset: false,
                },
            )
            .await
            {
                return;
            }
            if let Some(session) = &session
                && let Err(error) = shared.timeline_viewed(session, read_at)
            {
                tracing::warn!(%error,"recording timeline read");
            }
        }
        previous_working = Some(working);
        let interval = poll_interval(working, last_change.elapsed());
        // Keep a live follow while the Watch is open, until it has been
        // quiet a long time. Closing the stream drops it.
        if !released && last_change.elapsed() >= RELEASE_AFTER {
            transcript.release();
            released = true;
        }
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "transcript-content")]
    #[tokio::test(start_paused = true)]
    async fn same_file_reregistration_continues_the_stream() -> anyhow::Result<()> {
        use std::io::Write;
        use tokio::io::AsyncBufReadExt;
        let (home, session, path) = crate::context::transcript_fixture(Runtime::Claude);
        let front = machines::tests::test_front_with(home.path(), "studio", None).await;
        let shared = front.primary();
        let mut file = std::fs::File::create(&path)?;
        let registration = SessionUpsert {
            session_id: session.session_id,
            runtime: session.runtime,
            agent: session.agent,
            agent_source: session.agent_source,
            cwd: session.cwd,
            git_root: None,
            branch: None,
            inferred_committee: None,
            socket: None,
            token: None,
            claude_pid: None,
            ancestor_pids: vec![],
            transcript_path: session.transcript_path,
        };
        let first = shared.store.upsert_session(&registration)?;
        let (rx, mut tx) = tokio::io::duplex(4096);
        let mut lines = tokio::io::BufReader::new(rx).lines();
        let id = &registration.session_id;
        let read = async {
            let initial: TimelineUpdate = serde_json::from_str(&lines.next_line().await?.unwrap())?;
            assert!(!initial.reset);
            shared.store.set_session_state(id, SessionState::Ended)?;
            let next = shared.store.upsert_session(&registration)?;
            assert_ne!(first.incarnation, next.incarnation);
            writeln!(
                file,
                r#"{{"type":"user","message":{{"content":"second"}}}}"#
            )?;
            let second: TimelineUpdate = serde_json::from_str(&lines.next_line().await?.unwrap())?;
            assert!(!second.reset);
            assert_eq!(second.items.len(), 1);
            Ok(())
        };
        tokio::select! {
            result = read => result,
            _ = stream(shared,id,0,&mut tx) => anyhow::bail!("unexpected watch reset"),
        }
    }

    #[test]
    fn timeline_polling_backs_off_only_after_activity_grace() {
        let fast = Duration::from_millis(100);
        assert_eq!(poll_interval(true, Duration::from_secs(60)), fast);
        assert_eq!(poll_interval(false, Duration::ZERO), fast);
        assert_eq!(poll_interval(false, Duration::from_millis(1999)), fast);
        assert_eq!(
            poll_interval(false, Duration::from_secs(2)),
            Duration::from_secs(1)
        );
    }
}
