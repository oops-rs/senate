//! History is available to the local person, without changing the session list.

use super::*;
use crate::ipc::{
    SessionHistoryReply, SessionHistoryRow, SessionIndexProgress, SessionSearchReply,
};
use crate::timeline::{self, Index};
use serde::{Deserialize, Serialize};

#[derive(PartialEq, Eq)]
struct FileVersion {
    device: u64,
    inode: u64,
    size: u64,
    modified: Option<std::time::SystemTime>,
}

impl FileVersion {
    fn read(path: &Path) -> Option<Self> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        let (device, inode) = crate::fsmode::path_identity(path).ok()?;
        Some(Self {
            device,
            inode,
            size: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

#[derive(PartialEq, Eq)]
struct SourceVersion {
    path: PathBuf,
    runtime: Runtime,
    file: FileVersion,
    wal: Option<FileVersion>,
    commit: Option<[u8; 32]>,
}

type Sources = BTreeMap<String, SourceVersion>;

fn sources<'a>(sessions: impl IntoIterator<Item = &'a Session>) -> Sources {
    sessions
        .into_iter()
        .filter_map(|session| {
            let path = timeline::path(session)?;
            let file = FileVersion::read(&path)?;
            let agy = session.runtime == Runtime::Agy;
            let wal = agy
                .then(|| FileVersion::read(&path.with_extension("db-wal")))
                .flatten();
            let commit = agy.then(|| timeline::agy::commit_mark(&path)).flatten();
            Some((
                session.session_id.clone(),
                SourceVersion {
                    path,
                    runtime: session.runtime,
                    file,
                    wal,
                    commit,
                },
            ))
        })
        .collect()
}

#[derive(Clone)]
pub(super) struct Snapshot {
    sources: Arc<Sources>,
    index: Option<(u64, u64)>,
    pending: Option<SessionIndexProgress>,
}

/// What a pass writes about a session whatever its transcript holds
/// ([`crate::stats::scan::session`], and where its transcript is).
type Fact = (
    i64,
    &'static str,
    Option<CommitteeId>,
    Option<PathBuf>,
    Option<PathBuf>,
);
type Facts = BTreeMap<String, Fact>;

fn facts(sessions: &[Session]) -> Facts {
    sessions
        .iter()
        .map(|session| {
            (
                session.session_id.clone(),
                (
                    session.started_at.timestamp(),
                    session.runtime.as_str(),
                    session.committee().cloned(),
                    session.git_root.clone(),
                    timeline::path(session),
                ),
            )
        })
        .collect()
}

/// A pass reads again only the sessions whose facts or transcript file
/// changed since the last pass, and none at all when nothing did. One pass
/// in this long still reads them all: it retries a transcript that could
/// not be read last time though its file has not changed since.
const FULL_PASS_EVERY: Duration = Duration::from_secs(300);

/// A session's context record is brought up to date in the background at most
/// this often. Every update replaces the whole record on disk, and a pass
/// runs every few seconds while an agent works. Who asks for the context has
/// it read to the end then, so the record only has to stay close behind.
const CONTEXT_EVERY: Duration = Duration::from_secs(60);

/// What the last completed pass left behind.
struct Walked {
    /// When a pass last read every session.
    full_at: Instant,
    facts: Facts,
    sources: Arc<Sources>,
}

struct Status {
    progress: Option<SessionIndexProgress>,
    error: Option<String>,
    last_pass: Option<Snapshot>,
    active: Option<Snapshot>,
    walked: Option<Walked>,
    /// When each session's context record was last brought up to date.
    context_at: BTreeMap<String, Instant>,
}

pub(super) struct Background {
    status: Mutex<Status>,
    wake: tokio::sync::Notify,
    ready: watch::Sender<u64>,
    reader: Arc<tokio::sync::Mutex<()>>,
}

impl Default for Background {
    fn default() -> Self {
        Self {
            status: Mutex::new(Status {
                progress: Some(SessionIndexProgress {
                    indexed: 0,
                    total: 0,
                }),
                error: None,
                last_pass: None,
                active: None,
                walked: None,
                context_at: BTreeMap::new(),
            }),
            wake: tokio::sync::Notify::new(),
            ready: watch::channel(0).0,
            reader: Arc::default(),
        }
    }
}

impl Background {
    #[cfg(test)]
    pub(super) fn context_is_due(&self, id: &str) {
        lock(&self.status).context_at.remove(id);
    }

    pub(super) fn progress(&self) -> Option<SessionIndexProgress> {
        lock(&self.status).progress()
    }
}

impl Status {
    // Stats also consults this between passes, when no worker is active.
    fn progress(&self) -> Option<SessionIndexProgress> {
        self.progress.or_else(|| self.last_pass.as_ref()?.pending)
    }

    fn covers(&self, observed: &Sources, index: Option<(u64, u64)>) -> bool {
        self.last_pass.as_ref().is_some_and(|pass| {
            pass.pending.is_none() && pass.index == index && pass.sources.as_ref() == observed
        })
    }

    fn refreshing(&self, observed: &Sources, index: Option<(u64, u64)>) -> bool {
        self.active.as_ref().is_some_and(|active| {
            // Bootstrap can publish the new file before opening its schema.
            (active.index.is_none() || active.index == index) && active.sources.as_ref() == observed
        })
    }
}

fn index_busy(error: &anyhow::Error) -> bool {
    matches!(
        error
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

pub(super) async fn warm(shared: Arc<Shared>, mut shutdown: watch::Receiver<bool>) {
    let mut ticks = tokio::time::interval(Duration::from_secs(5));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = ticks.tick() => {}
            _ = shared.history_background.wake.notified() => {}
        }
        let build = shared.clone();
        let stop = shutdown.clone();
        let (done, result) = tokio::sync::oneshot::channel();
        let worker = std::thread::Builder::new()
            .name("senate-history".into())
            .spawn(move || {
                lower_index_priority();
                let _ = done.send(refresh_index(&build, &stop));
            });
        let result = match worker {
            Ok(_) => match result.await {
                Ok(result) => result,
                Err(error) => Err(error.into()),
            },
            Err(error) => Err(error.into()),
        };
        {
            let mut status = lock(&shared.history_background.status);
            status.progress = None;
            status.active = None;
            match result {
                Ok(pass) => {
                    status.last_pass = Some(pass);
                    status.error = None;
                }
                Err(error) if index_busy(&error) => {
                    // The next demand or periodic tick can complete this
                    // pass once the SQLite writer releases its reservation.
                    status.error = None;
                }
                Err(error) => {
                    let message = error.to_string();
                    if status.error.as_ref() != Some(&message) {
                        tracing::warn!(%error, "refreshing the private conversation index");
                    }
                    status.error = Some(message);
                }
            }
        }
        shared
            .history_background
            .ready
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        if *shutdown.borrow() {
            break;
        }
    }
}

#[allow(unsafe_code)]
fn lower_index_priority() {
    // SAFETY: These selectors affect only the dedicated current thread on
    // their respective platforms. Neither call reads any caller memory.
    #[cfg(target_os = "macos")]
    unsafe {
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(
                class: libc::c_uint,
                relative_priority: libc::c_int,
            ) -> libc::c_int;
        }
        const QOS_CLASS_UTILITY: libc::c_uint = 0x11;
        pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0);
    }
    #[cfg(target_os = "linux")]
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
}

pub(super) fn retain_registered(shared: &Shared, index: &mut Index) -> anyhow::Result<()> {
    // Called with history_index held, serializing membership re-read and
    // deletion with newly committed ACP occupancy and forget.
    let current = shared.store.all_sessions()?;
    index.retain(&current.iter().map(|s| s.session_id.as_str()).collect())
}

pub(super) fn refresh_index(
    shared: &Shared,
    shutdown: &watch::Receiver<bool>,
) -> anyhow::Result<Snapshot> {
    let mut sessions = shared.store.all_sessions()?;
    sessions.retain(|session| !shared.hosts.unpublished(&session.session_id));
    let mut snapshot = Snapshot {
        sources: Arc::new(sources(&sessions)),
        index: Index::identity(&shared.home),
        pending: None,
    };
    if sessions.is_empty() && snapshot.index.is_none() {
        return Ok(snapshot);
    }
    sessions
        .sort_unstable_by(|a, b| (b.last_seen, &b.session_id).cmp(&(a.last_seen, &a.session_id)));
    // Against the last pass, while it is recent and wrote this same index
    // file: a session whose facts and transcript file are as that pass
    // left them is not read again, and when that is all of them the pass
    // ends here, without opening the index. Most ticks do.
    let mut written = facts(&sessions);
    let (unchanged, full_at) = {
        let status = lock(&shared.history_background.status);
        let same_index = status
            .last_pass
            .as_ref()
            .is_some_and(|pass| pass.index == snapshot.index);
        match &status.walked {
            Some(last) if same_index && last.full_at.elapsed() < FULL_PASS_EVERY => {
                if last.facts == written && last.sources == snapshot.sources {
                    return Ok(snapshot);
                }
                let unchanged: BTreeSet<String> = written
                    .iter()
                    .filter(|(id, fact)| {
                        last.facts.get(*id) == Some(*fact)
                            && last.sources.get(*id) == snapshot.sources.get(*id)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                (unchanged, Some(last.full_at))
            }
            _ => (BTreeSet::new(), None),
        }
    };
    let total = sessions.len();
    {
        let mut status = lock(&shared.history_background.status);
        status.context_at.retain(|id, _| written.contains_key(id));
        status.progress = Some(SessionIndexProgress { indexed: 0, total });
        status.active = Some(snapshot.clone());
    }
    let mut index = {
        let _guard = shared.history_index.blocking_lock();
        let mut index = Index::open_with_context(&shared.home, shared.config.context.enabled)?;
        crate::context::store::enforce_policy(&index.0, shared.config.context)?;
        snapshot.index = Index::identity(&shared.home);
        retain_registered(shared, &mut index)?;
        index
    };
    let mut capped = 0;
    let mut indexed = 0;
    for (position, old) in sessions.into_iter().enumerate() {
        if *shutdown.borrow() {
            break;
        }
        let mut poll_context = shared.config.context.enabled
            && lock(&shared.history_background.status)
                .context_at
                .get(&old.session_id)
                .is_none_or(|at| at.elapsed() >= CONTEXT_EVERY);
        const MAX_SLICES: usize = 8;
        for slice in 1..=MAX_SLICES {
            if unchanged.contains(&old.session_id) {
                break;
            }
            let (changed, more) = {
                let _guard = shared.history_index.blocking_lock();
                // Recheck the live store under the same lock used by forget.
                match shared.store.session(&old.session_id)? {
                    Some(mut session) => {
                        let verified = shared.context_provenance(&session)?;
                        if session.runtime != Runtime::Acp
                            && let Some(path) = timeline::path(&session)
                        {
                            let authorized = verified
                                .then(|| {
                                    crate::context::source::authorized_path(
                                        &shared.home,
                                        session.runtime,
                                        &path,
                                    )
                                })
                                .flatten();
                            if let Some(path) = authorized {
                                session.transcript_path = Some(path.to_string_lossy().into_owned());
                            } else {
                                // Agy has a profile fallback even without a hint.
                                if session.runtime == Runtime::Agy {
                                    break;
                                }
                                session.transcript_path = None;
                            }
                        }
                        let (changed, mut more) = index.refresh_one(&session)?;
                        if poll_context
                            && verified
                            && session.is_live()
                            && shared.store.sleeping_phase(&session.session_id)?.is_none()
                        {
                            use crate::context::store::Progress;
                            let progress = crate::context::store::refresh_background_slice(
                                &shared.home,
                                &mut index.0,
                                &session,
                                shared.config.context,
                                || *shutdown.borrow(),
                            )
                            .unwrap_or(Progress::Deferred);
                            poll_context = progress == Progress::Advance;
                            more |= poll_context;
                            match progress {
                                // Unfinished: the next slice or pass goes on.
                                Progress::Advance => {}
                                Progress::Deferred => {
                                    written.remove(&old.session_id);
                                }
                                Progress::Idle => {
                                    lock(&shared.history_background.status)
                                        .context_at
                                        .insert(session.session_id.clone(), Instant::now());
                                }
                            }
                        }
                        (changed, more)
                    }
                    None => (false, false),
                }
            };
            if more && slice == MAX_SLICES {
                // Yield to later sessions, but keep search results partial
                // until a subsequent pass finishes this source.
                capped += 1;
                written.remove(&old.session_id);
            }
            if changed || more {
                std::thread::sleep(Duration::from_millis(4));
            }
            if !more || *shutdown.borrow() {
                break;
            }
        }
        indexed = position + 1 - capped;
        lock(&shared.history_background.status).progress =
            Some(SessionIndexProgress { indexed, total });
    }
    if indexed < total || *shutdown.borrow() {
        snapshot.pending = Some(SessionIndexProgress { indexed, total });
    }
    if !*shutdown.borrow() {
        lock(&shared.history_background.status).walked = Some(Walked {
            // A pass that skipped a session leaves the last full one's time.
            full_at: full_at
                .filter(|_| !unchanged.is_empty())
                .unwrap_or_else(Instant::now),
            facts: written,
            sources: snapshot.sources.clone(),
        });
    }
    // Publish the inputs observed before the walk. A request for an append
    // that arrived during the pass may still need a later pass.
    Ok(snapshot)
}

#[cfg(test)]
#[tokio::test]
async fn capped_history_indexes_later_session_before_ninth_slice() -> anyhow::Result<()> {
    use std::io::Write;
    let home = tempfile::tempdir()?;
    let front = machines::tests::test_front_with(home.path(), "studio", None).await;
    let shared = front.primary();
    let dir = home.path().join("acp");
    std::fs::create_dir_all(&dir)?;
    // Newest first, with descending ID as the tie-breaker.
    for id in ["a", "z"] {
        let path = dir.join(format!("{id}.jsonl"));
        let mut file = std::fs::File::create(&path)?;
        if id == "z" {
            let padding = format!("{{}}{}\n", " ".repeat(65533));
            for _ in 0..512 {
                file.write_all(padding.as_bytes())?;
            }
        }
        writeln!(file, r#"{{"type":"user","text":"needle {id}"}}"#)?;
        shared.store.upsert_session(&SessionUpsert {
            session_id: format!("acp:{id}"),
            runtime: Runtime::Acp,
            agent: id.parse()?,
            agent_source: crate::agent::AgentSource::Session,
            cwd: home.path().into(),
            git_root: None,
            branch: None,
            inferred_committee: None,
            socket: None,
            token: None,
            claude_pid: None,
            ancestor_pids: vec![],
            transcript_path: Some(path.display().to_string()),
        })?;
    }
    for (indexing, hits) in [(true, 1), (false, 2)] {
        let build = shared.clone();
        let pass =
            tokio::task::spawn_blocking(move || refresh_index(&build, &watch::channel(false).1))
                .await??;
        {
            let mut status = lock(&shared.history_background.status);
            status.last_pass = Some(pass);
            status.active = None;
            status.progress = None;
        }
        let reply = shared
            .on_history_search("needle".into(), None, None, None)
            .await
            .unwrap();
        assert_eq!(reply.indexing, indexing);
        let expected = indexing.then_some(SessionIndexProgress {
            indexed: 1,
            total: 2,
        });
        assert_eq!(shared.history_background.progress(), expected);
        assert_eq!(reply.progress, expected);
        assert_eq!(reply.hits.len(), hits);
        assert!(reply.hits.iter().any(|hit| hit.session_id == "acp:a"));
        if !indexing {
            assert!(reply.hits.iter().any(|hit| hit.session_id == "acp:z"));
        }
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct Before {
    last: chrono::DateTime<chrono::Utc>,
    session_id: String,
    committee: Option<CommitteeId>,
}

impl Shared {
    // Preserve the name seen on an explicit end hook, or when History first
    // encounters a legacy row. Older alias changes cannot be reconstructed.
    pub(super) fn remember_history_name(&self, session: &Session) -> Result<(), StoreError> {
        let cache = lock(&self.display_aliases);
        let aliases = cache.as_ref().map(|(_, aliases)| aliases);
        let committee = session.committee();
        let alias = committee.and_then(|c| aliases?.alias_of(c, &session.agent).cloned());
        let shown = senate_core::alias::display_name(aliases, committee, &session.agent);
        self.store
            .remember_history_name(&session.session_id, alias.as_ref(), &shown)
    }

    fn history_sessions(&self) -> Result<Vec<(Session, Option<EventId>, bool)>, IpcError> {
        let paths = Paths::new(&self.home);
        let running: BTreeSet<_> = crate::host::running_ids(&paths)
            .map_err(IpcError::internal)?
            .into_iter()
            .collect();
        let hosted: HashMap<_, _> = self
            .store
            .hosted_sessions()
            .map_err(internal)?
            .into_iter()
            .map(|(session, id)| (session.session_id, id))
            .collect();
        Ok(self
            .store
            .all_sessions()
            .map_err(internal)?
            .into_iter()
            .filter(|session| !self.hosts.unpublished(&session.session_id))
            .map(|session| {
                let host = hosted.get(&session.session_id).cloned();
                let live = host
                    .as_ref()
                    .map_or_else(|| session.is_live(), |host| running.contains(host));
                (session, host, live)
            })
            .collect())
    }

    pub(super) async fn on_history(
        self: &Arc<Self>,
        committee: Option<CommitteeId>,
        before: Option<String>,
        limit: Option<usize>,
    ) -> Result<SessionHistoryReply, IpcError> {
        let before = before
            .map(|before| serde_json::from_str::<Before>(&before))
            .transpose()
            .map_err(|_| IpcError::bad_request("invalid session history cursor"))?;
        if before
            .as_ref()
            .is_some_and(|before| before.committee != committee)
        {
            return Err(IpcError::bad_request(
                "history cursor belongs to a different committee",
            ));
        }
        self.refresh_display_aliases().await;
        let shared = self.clone();
        tokio::task::spawn_blocking(move || {
            let retired = shared.store.retired_hosted_sessions().map_err(internal)?;
            let mut sessions = shared.history_sessions()?;
            sessions.retain(|(session, host, live)| {
                !live
                    && committee
                        .as_ref()
                        .is_none_or(|committee| session.committee() == Some(committee))
                    && before.as_ref().is_none_or(|before| {
                        (session.last_seen, &session.session_id) < (before.last, &before.session_id)
                    })
                    && (host.is_some()
                        || retired.contains(&session.session_id)
                        || timeline::path(session).is_some_and(|path| {
                            std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
                        }))
            });
            sessions.sort_unstable_by(|(a, _, _), (b, _, _)| {
                (b.last_seen, &b.session_id).cmp(&(a.last_seen, &a.session_id))
            });
            let limit = limit.unwrap_or(60).clamp(1, 300);
            let more = sessions.len() > limit;
            sessions.truncate(limit);
            let next_before = if more {
                sessions
                    .last()
                    .map(|(session, _, _)| {
                        serde_json::to_string(&Before {
                            last: session.last_seen,
                            session_id: session.session_id.clone(),
                            committee,
                        })
                    })
                    .transpose()
                    .map_err(IpcError::internal)?
            } else {
                None
            };
            let mut rows = Vec::with_capacity(sessions.len());
            for (session, host, _) in sessions {
                let metadata = timeline::path(&session)
                    .and_then(|path| lock(&shared.history_titles).metadata(&path, session.runtime));
                // Availability of a native resume is a local indication. The
                // runtime can still reject credentials, directory, or thread.
                let readable = metadata.is_some();
                let restorable = host.is_some() && readable && session.committee().is_some();
                if shared
                    .store
                    .history_name(&session.session_id)
                    .map_err(internal)?
                    .is_none()
                {
                    shared.remember_history_name(&session).map_err(internal)?;
                }
                let (alias, shown_name) = shared
                    .store
                    .history_name(&session.session_id)
                    .map_err(internal)?
                    .unwrap_or((None, senate_core::alias::short_name(&session.agent)));
                let model = shared
                    .store
                    .hosted_model(&session.session_id)
                    .map_err(internal)?;
                let title = metadata.and_then(|meta| meta.title);
                rows.push(SessionHistoryRow {
                    session_id: session.session_id.clone(),
                    primary: session.agent.clone(),
                    alias,
                    shown_name: Some(shown_name),
                    committee: session.committee().cloned(),
                    runtime: session.runtime,
                    model,
                    dir: session.cwd,
                    branch: session.branch,
                    title,
                    started_at: session.started_at,
                    last_activity: session.last_seen,
                    readable,
                    restorable,
                    item_count: None,
                });
            }
            Ok(SessionHistoryReply { rows, next_before })
        })
        .await
        .map_err(IpcError::internal)?
    }

    pub(super) async fn on_history_search(
        self: &Arc<Self>,
        query: String,
        committee: Option<CommitteeId>,
        limit: Option<usize>,
        cursor: Option<String>,
    ) -> Result<SessionSearchReply, IpcError> {
        if query.trim().is_empty()
            || query.len() > 512
            || query.contains('\0')
            || cursor.as_ref().is_some_and(|cursor| cursor.len() > 512)
        {
            return Err(IpcError::bad_request(
                "invalid session search query or cursor",
            ));
        }
        let reader = self.history_background.reader.clone().lock_owned().await;
        let mut ready = self.history_background.ready.subscribe();
        let shared = self.clone();
        let first = cursor.is_none();
        let (reader, sessions, observed) = tokio::task::spawn_blocking(move || {
            let sessions = shared.history_sessions()?;
            let observed = first.then(|| sources(sessions.iter().map(|(s, _, _)| s)));
            Ok::<_, IpcError>((reader, sessions, observed))
        })
        .await
        .map_err(IpcError::internal)??;
        if let Some(observed) = &observed {
            let identity = Index::identity(&self.home);
            let (current, refreshing) = {
                let status = lock(&self.history_background.status);
                (
                    status.covers(observed, identity),
                    status.refreshing(observed, identity),
                )
            };
            if !current {
                if !refreshing {
                    self.history_background.wake.notify_one();
                }
                // Let a small refresh finish without delaying partial results
                // while a large refresh catches up.
                let _ = tokio::time::timeout(Duration::from_millis(100), ready.changed()).await;
            }
        }
        let shared = self.clone();
        tokio::task::spawn_blocking(move || {
            let _reader = reader;
            let identity = Index::identity(&shared.home);
            let progress = {
                let status = lock(&shared.history_background.status);
                if let Some(error) = &status.error {
                    return Err(IpcError::internal(error));
                }
                let pending = status
                    .last_pass
                    .as_ref()
                    .is_some_and(|pass| pass.pending.is_some());
                (pending
                    || observed
                        .as_ref()
                        .is_some_and(|observed| !status.covers(observed, identity)))
                .then(|| {
                    status.progress().unwrap_or(SessionIndexProgress {
                        indexed: 0,
                        total: sessions.len(),
                    })
                })
            };
            if identity.is_none() {
                return Ok(SessionSearchReply {
                    hits: Vec::new(),
                    next_cursor: None,
                    indexing: progress.is_some(),
                    progress,
                });
            }
            let visible = sessions
                .iter()
                .filter(|(session, _, _)| {
                    committee
                        .as_ref()
                        .is_none_or(|committee| session.committee() == Some(committee))
                })
                .map(|(session, _, live)| (session.session_id.as_str(), *live))
                .collect();
            let result = Index::open_read(&shared.home).and_then(|index| {
                index.search(
                    &query,
                    committee.as_ref().map(CommitteeId::as_ref),
                    cursor.as_deref(),
                    limit.unwrap_or(40).clamp(1, 100),
                    &visible,
                )
            });
            let mut reply = match result {
                Ok(reply) => reply,
                // A reader can see the new database file before the initial
                // schema transaction commits. The worker reports persistent
                // errors once the pass ends.
                Err(error) if cursor.is_none() && (progress.is_some() || index_busy(&error)) => {
                    SessionSearchReply {
                        hits: Vec::new(),
                        next_cursor: None,
                        indexing: true,
                        progress,
                    }
                }
                Err(error) if cursor.is_some() => {
                    return Err(IpcError::bad_request(error.to_string()));
                }
                Err(error) => return Err(IpcError::internal(error)),
            };
            if progress.is_some() {
                reply.indexing = true;
                reply.progress = progress;
                reply.next_cursor = None;
            }
            Ok(reply)
        })
        .await
        .map_err(IpcError::internal)?
    }

    pub(super) async fn on_history_forget(self: &Arc<Self>, id: String) -> Result<(), IpcError> {
        let _binding = self.session_bindings.write().await;
        let shared = self.clone();
        tokio::task::spawn_blocking(move || {
            // Wait for the current bounded batch. Reads may already be
            // current while a background pass is refreshing statistics.
            let _guard = shared.history_index.blocking_lock();
            let paths = Paths::new(&shared.home);
            let session = shared.timeline_session(&id)?;
            let host = shared.store.session_host(&id).map_err(internal)?;
            let running = match host.as_ref() {
                Some(host) => crate::host::running(&paths, host).map_err(IpcError::internal)?,
                None => session.is_live(),
            };
            if running
                || shared
                    .store
                    .paused(&session.agent)
                    .map_err(internal)?
                    .is_some()
            {
                return Err(IpcError::bad_request(
                    "stop the session before forgetting it",
                ));
            }
            if Index::exists(&shared.home) {
                Index::open(&shared.home)
                    .and_then(|mut index| index.remove(std::slice::from_ref(&id)))
                    .map_err(IpcError::internal)?;
            }
            if shared
                .store
                .delete_sessions(std::slice::from_ref(&id), &paths)
                .map_err(internal)?
                == 0
            {
                return Err(IpcError::bad_request("the session is no longer stopped"));
            }
            shared.no_longer_working(&id);
            shared.publish(WatchEvent::Sessions);
            Ok(())
        })
        .await
        .map_err(IpcError::internal)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{agy_fixture, transcript_fixture};

    /// The WAL of a reused size and an equal time still names a new commit.
    #[test]
    fn an_agy_commit_alone_makes_a_source_new() {
        let (_home, session, path) = transcript_fixture(Runtime::Agy);
        let db = agy_fixture::create(&path);
        agy_fixture::user(&db, 0, 4, "tick");
        let before = sources([&session]);
        assert!(sources([&session]) == before);
        agy_fixture::user(&db, 0, 4, "tock");
        let mut after = sources([&session]);
        let id = &session.session_id;
        let (old, new) = (&before[id], after.get_mut(id).unwrap());
        // Make the files look the same, whatever this platform gave them.
        new.file.modified = old.file.modified;
        let (old_wal, new_wal) = (old.wal.as_ref().unwrap(), new.wal.as_mut().unwrap());
        (new_wal.size, new_wal.modified) = (old_wal.size, old_wal.modified);
        assert!(after != before);
    }
}
