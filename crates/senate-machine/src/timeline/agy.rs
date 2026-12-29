//! Local read-only Antigravity CLI conversations, read only through
//! Agentamer. Only committed steps are visible, at the cadence Antigravity
//! persists them. The root database is the only source, pinned to the
//! conversation its file name names. No transcript leaves the bridge socket.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use agentamer::transcript::{
    AgyFollow, ContentCursor, ContentRecord, Cursor, Error as ContentError, Kind, Limits, Source,
    Transcript as Native,
};
use chrono::{DateTime, Utc};

use super::{FRAME_BUDGET, MAX_ITEMS, Page, content};
use crate::ipc::{TimelineDirection as Direction, TimelineItem, TimelineKind, TimelineUnavailable};
use crate::session::{Runtime, Session, agy_session_key};

// A step can be split into reasoning/reply or multiple Senate messages.
// Reserve stable positions without renumbering a record when its text changes.
pub(super) const SLOTS: u64 = 65_536;
// Saved follows are bound to these limits. Keep them fixed.
const WATCH: Limits = Limits {
    records: 64,
    bytes: 16 << 20,
    record_bytes: 8 << 20,
};

pub(super) fn path(session: &Session) -> Option<PathBuf> {
    let id = Runtime::Agy.native_id(&session.session_id)?;
    if agy_session_key(id).as_deref() != Some(session.session_id.as_str()) {
        return None;
    }
    let filename = format!("{id}.db");
    if let Some(hint) = session.transcript_path.as_deref().map(Path::new)
        && hint.is_absolute()
        && hint
            .file_name()
            .is_some_and(|name| name == filename.as_str())
    {
        return Some(hint.to_owned());
    }
    dirs::home_dir().and_then(|home| agentamer::harness::agy::conversation_db_path(&home, id))
}

#[derive(Debug)]
pub(crate) enum Error {
    Missing,
    Busy,
    Unsupported,
    Unreadable,
    Reset,
}

impl Error {
    pub(crate) fn reason(&self) -> Option<TimelineUnavailable> {
        match self {
            Self::Missing => None,
            Self::Unsupported => Some(TimelineUnavailable::UnsupportedSchema),
            _ => Some(TimelineUnavailable::TemporarilyUnreadable),
        }
    }

    pub(crate) fn message(&self) -> &'static str {
        match self {
            Self::Missing => "the Antigravity conversation database is missing",
            Self::Unsupported => "the Antigravity conversation format is unsupported",
            _ => "the Antigravity conversation database could not be read",
        }
    }
}

impl From<ContentError> for Error {
    fn from(error: ContentError) -> Self {
        match error {
            ContentError::Busy => Self::Busy,
            ContentError::Io => Self::Unreadable,
            ContentError::Reset | ContentError::InvalidCursor => Self::Reset,
            _ => Self::Unsupported,
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct FileStamp {
    id: (u64, u64),
    modified: Option<SystemTime>,
    len: u64,
}

impl FileStamp {
    fn read(path: &Path) -> Result<Self> {
        let metadata = fs::symlink_metadata(path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Error::Missing
            } else {
                Error::Unreadable
            }
        })?;
        if !metadata.is_file() {
            return Err(Error::Unreadable);
        }
        Ok(Self {
            id: crate::fsmode::path_identity(path).map_err(|_| Error::Unreadable)?,
            modified: metadata.modified().ok(),
            len: metadata.len(),
        })
    }
}

/// What SQLite writes anew with each commit to a WAL database: the change
/// count, frame count, checksum and salts in the header of its `-shm` file.
/// Times and sizes miss a commit. A reused WAL keeps its size, and Windows
/// can give two writes one time. `None` when there is no such file.
pub(crate) fn commit_mark(path: &Path) -> Option<[u8; 32]> {
    let path = path.with_extension("db-shm");
    if !fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(8)).ok()?;
    let mut mark = [0; 32];
    file.read_exact(&mut mark).ok()?;
    Some(mark)
}

/// The database, its WAL and its last commit, to skip a read when none
/// changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Stamp {
    main: FileStamp,
    wal: Option<FileStamp>,
    #[serde(default)]
    commit: Option<[u8; 32]>,
}

impl Stamp {
    fn read(path: &Path) -> Result<Self> {
        let main = FileStamp::read(path)?;
        let wal = match FileStamp::read(&path.with_extension("db-wal")) {
            Ok(wal) => Some(wal),
            Err(Error::Missing) => None,
            Err(error) => return Err(error),
        };
        Ok(Self {
            main,
            wal,
            commit: commit_mark(path),
        })
    }

    fn modified(self) -> Option<DateTime<Utc>> {
        self.main
            .modified
            .max(
                self.wal
                    .filter(|wal| wal.len > 32)
                    .and_then(|wal| wal.modified),
            )
            .map(Into::into)
    }
}

/// The conversation the file name names, and no other.
fn source(path: &Path) -> Result<Native> {
    let id = path
        .file_stem()
        .and_then(|name| name.to_str())
        .ok_or(Error::Unsupported)?;
    Ok(Native::open(Source::agy_database(path).expect_session(id))?)
}

fn same_step(a: &ContentRecord, b: &ContentRecord) -> bool {
    a.event.position / 2 == b.event.position / 2
}

fn index(seq: u64) -> i64 {
    (seq / SLOTS) as i64 - 1
}

/// Every step in order, through the same selection as a JSONL page.
pub(crate) fn page_for(
    path: &Path,
    direction: Direction,
    cursor: Option<u64>,
    limit: usize,
    person: Option<&str>,
) -> Result<Page> {
    Stamp::read(path)?;
    let reader = source(path)?;
    let view = reader.content();
    let mut edge = ContentCursor::default();
    let mut items = VecDeque::new();
    let mut more = true;
    super::select_page(direction, cursor, limit, person, || {
        while items.is_empty() && more {
            let page = view.poll(&edge, Limits::default())?;
            for step in page.records.chunk_by(same_step) {
                items.extend(content::agy_step(step));
            }
            more = page.more;
            edge = page.next;
        }
        Ok(items.pop_front().map(|item| (item, false)))
    })
}

/// A live follow of the database: new steps, and the pending and latest
/// ones again whenever they change. Its continuation is the search
/// checkpoint. The field names match the native reader's checkpoint, so
/// a saved index resumes from its high step.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Watch {
    path: PathBuf,
    id: (u64, u64),
    /// Unchanged files since the last full drain need no read.
    stamp: Option<Stamp>,
    after: u64,
    high: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    follow: Option<AgyFollow>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    recent: BTreeMap<i64, Recent>,
    queued: VecDeque<TimelineItem>,
    #[serde(skip)]
    reader: Option<Native>,
}

// Keep recent bodies only in the live Watch. On search resume, the
// database upsert deduplicates unchanged bodies. Save just slot positions
// and search categories so a retraction also invalidates stale hits.
#[derive(serde::Serialize, serde::Deserialize)]
struct Recent {
    slots: Vec<(u64, Option<u8>)>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pending: bool,
    #[serde(skip)]
    items: Vec<TimelineItem>,
}

impl Watch {
    /// Join after the step that holds `after`: its pending and latest
    /// steps come again first.
    pub(crate) fn open(path: PathBuf, after: u64) -> Result<Self> {
        let stamp = Stamp::read(&path)?;
        let reader = source(&path)?;
        let edge = u64::try_from(index(after)).ok();
        let follow = reader.content().agy_follow(edge, WATCH)?;
        Ok(Self {
            path,
            id: stamp.main.id,
            stamp: None,
            after,
            high: follow.step().map_or(-1, |step| step as i64),
            follow: Some(follow),
            recent: BTreeMap::new(),
            queued: VecDeque::new(),
            reader: Some(reader),
        })
    }

    /// Drop the follow's idle connection and cache. The next read rebuilds
    /// them from the continuation.
    pub(crate) fn release(&self) {
        if let Some(follow) = &self.follow {
            follow.release_cache();
        }
    }

    pub(crate) fn updates(&mut self, path: &Path) -> Result<Vec<TimelineItem>> {
        if path != self.path {
            return Err(Error::Reset);
        }
        let stamp = Stamp::read(path)?;
        if stamp.main.id != self.id {
            return Err(Error::Reset);
        }
        // A checkpoint from the native reader joins at once.
        if self.follow.is_none() {
            self.stamp = None;
        }
        while self.stamp != Some(stamp) {
            match self.read_changes(stamp) {
                Ok(()) if !self.queued.is_empty() => break,
                Ok(()) => {}
                // Do not reset a watch on transient writer contention.
                Err(Error::Busy) => return Ok(Vec::new()),
                Err(error) => return Err(error),
            }
        }
        let mut size = 0;
        let mut output = Vec::new();
        while let Some(item) = self.queued.front() {
            size += super::wire_size(item);
            if size > FRAME_BUDGET || output.len() == MAX_ITEMS {
                break;
            }
            output.extend(self.queued.pop_front());
        }
        Ok(output)
    }

    pub(super) fn index_batch(&mut self, path: &Path) -> Result<(Vec<TimelineItem>, bool)> {
        let prior = self.high;
        let items = self.updates(path)?;
        // A full batch can span several IPC frames. Draining its last
        // frame leaves high unchanged, but the next batch is still due.
        // Busy with no progress must still yield to a later pass.
        let more = (!self.queued.is_empty() || self.stamp.is_none())
            && (self.high > prior || !items.is_empty());
        Ok((items, more))
    }

    fn read_changes(&mut self, stamp: Stamp) -> Result<()> {
        let reader = match self.reader.take() {
            Some(reader) => reader,
            None => source(&self.path)?,
        };
        let view = reader.content();
        let edge = u64::try_from(self.high).ok();
        let follow = match &self.follow {
            Some(saved) if saved.step() == edge => saved,
            Some(_) => return Err(Error::Reset),
            // A checkpoint from the native reader resumes at its high step.
            None => self.follow.insert(view.agy_follow(edge, WATCH)?),
        };
        // A split frame can receive revisions but must not run ahead of
        // its queued rows.
        let through = edge.filter(|_| !self.queued.is_empty());
        let changes = view.poll_agy(follow, through, WATCH)?;
        let (revised, new) = changes.records.split_at(changes.revised);
        let mut changed = BTreeMap::new();
        for records in revised.chunk_by(same_step).chain(new.chunk_by(same_step)) {
            let idx = (records[0].event.position / 2) as i64;
            let items = content::agy_step(records);
            let slots = slots(&items);
            let pending = records[0].agy_step_pending == Some(true);
            if let Some(old) = self.recent.get_mut(&idx) {
                // A replacement can update or add a slot, but the Watch
                // protocol cannot retract one. Rebuild instead.
                if old.slots.iter().any(|slot| !slots.contains(slot)) {
                    return Err(Error::Reset);
                }
                old.pending = pending;
                if old.items == items {
                    continue;
                }
            }
            changed.extend(items.iter().map(|item| (item.seq, item.clone())));
            self.recent.insert(
                idx,
                Recent {
                    slots,
                    pending,
                    items,
                },
            );
        }
        // Agentamer rereads pending steps and the last two.
        let last: Vec<i64> = self.recent.keys().rev().take(2).copied().collect();
        self.recent
            .retain(|idx, recent| recent.pending || last.contains(idx));
        while self.recent.len() > 256 {
            self.recent.pop_first();
        }
        self.high = changes.next.step().map_or(-1, |step| step as i64);
        self.follow = Some(changes.next);
        self.stamp = (through.is_none() && !changes.more).then_some(stamp);
        if !changed.is_empty() {
            for item in self.queued.drain(..) {
                changed.entry(item.seq).or_insert(item);
            }
        }
        self.queued.extend(changed.into_values());
        self.reader = Some(reader);
        Ok(())
    }
}

fn slots(items: &[TimelineItem]) -> Vec<(u64, Option<u8>)> {
    items
        .iter()
        .map(|item| {
            (
                item.seq,
                super::search::text(&item.kind).map(|(kind, _)| kind),
            )
        })
        .collect()
}

#[derive(Default)]
pub(super) struct Title {
    stamp: Option<Stamp>,
    title: Option<String>,
    cursor: ContentCursor,
}

impl Title {
    pub(super) fn read(&mut self, path: &Path) -> Option<super::SidebarTranscript> {
        let stamp = Stamp::read(path).ok()?;
        if self
            .stamp
            .is_some_and(|old| old.main.id != stamp.main.id || old.main.len > stamp.main.len)
        {
            *self = Self::default();
        }
        if self.stamp != Some(stamp) && (self.title.is_some() || self.find(path).is_ok()) {
            self.stamp = Some(stamp);
        }
        Some(super::SidebarTranscript {
            modified: stamp.modified(),
            title: self.title.clone(),
        })
    }

    /// The first line of the first prompt, read up to a step still running.
    fn find(&mut self, path: &Path) -> Result<()> {
        let reader = source(path)?;
        let view = reader.content();
        let limits = Limits {
            records: 16,
            ..Limits::default()
        };
        loop {
            let page = view.poll(&self.cursor, limits).inspect_err(|_| {
                self.cursor = ContentCursor::default();
            })?;
            for step in page.records.chunk_by(same_step) {
                if step[0].agy_step_pending == Some(true) {
                    return Ok(());
                }
                if let Some(title) = content::agy_step(step).iter().find_map(|item| {
                    let TimelineKind::UserMessage { text } = &item.kind else {
                        return None;
                    };
                    text.lines()
                        .next()
                        .map(|first| first.chars().take(60).collect())
                }) {
                    self.title = Some(title);
                    return Ok(());
                }
            }
            self.cursor = page.next;
            if !page.more {
                return Ok(());
            }
        }
    }
}

/// Generation counters since `cursor`. A changed tail rereads from the
/// start: points are keyed by response, so a reread rewrites them in place.
pub(super) fn usage(path: &Path, cursor: &mut Option<Cursor>) -> Result<Vec<crate::stats::Usage>> {
    let reader = source(path)?;
    let mut usage = Vec::new();
    let mut retried = false;
    loop {
        let batch = match reader.poll(cursor.get_or_insert_default(), Limits::default()) {
            Err(ContentError::Reset | ContentError::InvalidCursor) if !retried => {
                retried = true;
                *cursor = None;
                continue;
            }
            batch => batch?,
        };
        // A generation precedes its first step. Without its own start
        // time it takes that step's.
        let mut untimed = None;
        for event in &batch.events {
            let at = event.timestamp.as_deref().and_then(content::agy_time);
            if event.kind == Kind::Usage {
                let (Some(id), Some(tokens)) = (&event.request_id, event.usage) else {
                    continue;
                };
                let tokens = crate::stats::Tokens {
                    input: tokens.input.unwrap_or_default(),
                    output: tokens.output.unwrap_or_default(),
                };
                untimed = at.is_none().then(|| (format!("a{id}"), tokens));
                usage.extend(at.map(|at| crate::stats::Usage {
                    key: format!("a{id}"),
                    at: at.timestamp(),
                    tokens,
                    cumulative: false,
                }));
            } else if event.position % 2 == 0
                && let Some(at) = at
                && let Some((key, tokens)) = untimed.take()
            {
                usage.push(crate::stats::Usage {
                    key,
                    at: at.timestamp(),
                    tokens,
                    cumulative: false,
                });
            }
        }
        *cursor = Some(batch.next);
        if !batch.more {
            return Ok(usage);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, params};

    fn varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn pb_int(field: u32, v: u64, out: &mut Vec<u8>) {
        varint((field as u64) << 3, out);
        varint(v, out);
    }

    fn pb_bytes(field: u32, data: &[u8], out: &mut Vec<u8>) {
        varint(((field as u64) << 3) | 2, out);
        varint(data.len() as u64, out);
        out.extend_from_slice(data);
    }

    #[test]
    fn watch_updates_scans_past_more_than_one_page_of_cleared_steps() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("442df79f-a565-400b-a774-dbeece66f1e6.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA user_version = 1;
             CREATE TABLE battle_mode_infos(idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE executor_metadata(idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY, data BLOB, size INTEGER);
             CREATE TABLE parent_references(idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE steps(
                 idx INTEGER PRIMARY KEY,
                 step_type INTEGER,
                 status INTEGER,
                 has_subtrajectory NUMERIC,
                 metadata BLOB,
                 error_details BLOB,
                 permissions BLOB,
                 task_details BLOB,
                 render_info BLOB,
                 step_payload BLOB,
                 step_format INTEGER
             );
             CREATE TABLE trajectory_meta(
                 trajectory_id TEXT PRIMARY KEY,
                 cascade_id TEXT,
                 trajectory_type INTEGER,
                 source INTEGER
             );
             CREATE TABLE trajectory_metadata_blob(id TEXT PRIMARY KEY, data BLOB);
             INSERT INTO trajectory_meta VALUES ('traj-1', '442df79f-a565-400b-a774-dbeece66f1e6', 1, 1);
             INSERT INTO trajectory_metadata_blob VALUES ('main', X'');",
        )
        .unwrap();

        // Insert more than one poll (64) of cleared steps (status = 5), which
        // which show no TimelineItems.
        let skipped = WATCH.records as i64 + 10;
        for idx in 0..skipped {
            conn.execute(
                "INSERT INTO steps (idx, step_type, status, metadata, step_payload, step_format)
                 VALUES (?1, 132, 5, X'', X'', 0)",
                [idx],
            )
            .unwrap();
        }

        // Append a USER (14), status=3 step with source=SYSTEM_SDK (6) carrying a Senate message.
        let mut meta = Vec::new();
        pb_int(3, 6, &mut meta);
        let msg = "[senate · commons · seq 416 · from [speaker] · note in thread 415]\n│ delivered";
        let mut text_item = Vec::new();
        pb_bytes(1, msg.as_bytes(), &mut text_item);
        let mut user_input = Vec::new();
        pb_bytes(3, &text_item, &mut user_input);
        let mut payload = Vec::new();
        pb_int(1, 14, &mut payload);
        pb_int(4, 3, &mut payload);
        pb_bytes(19, &user_input, &mut payload);

        conn.execute(
            "INSERT INTO steps (idx, step_type, status, metadata, step_payload, step_format)
             VALUES (?1, 14, 3, ?2, ?3, 0)",
            params![skipped, meta, payload],
        )
        .unwrap();
        drop(conn);

        let mut watch = Watch::open(db_path.clone(), 0).unwrap();
        let items = watch.updates(&db_path).unwrap();
        assert!(
            items.iter().any(|item| matches!(
                &item.kind,
                TimelineKind::SenateMessage {
                    committee: Some(c),
                    seq: Some(416),
                    ..
                } if c == "commons"
            )),
            "expected updates() to scan past {skipped} cleared steps and find seq 416, got: {items:?}"
        );
    }

    #[test]
    fn watch_tracks_streaming_cursor_step_until_completion() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("442df79f-a565-400b-a774-dbeece66f1e6.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA user_version = 1;
             CREATE TABLE battle_mode_infos(idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE executor_metadata(idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY, data BLOB, size INTEGER);
             CREATE TABLE parent_references(idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE steps(
                 idx INTEGER PRIMARY KEY,
                 step_type INTEGER,
                 status INTEGER,
                 has_subtrajectory NUMERIC,
                 metadata BLOB,
                 error_details BLOB,
                 permissions BLOB,
                 task_details BLOB,
                 render_info BLOB,
                 step_payload BLOB,
                 step_format INTEGER
             );
             CREATE TABLE trajectory_meta(
                 trajectory_id TEXT PRIMARY KEY,
                 cascade_id TEXT,
                 trajectory_type INTEGER,
                 source INTEGER
             );
             CREATE TABLE trajectory_metadata_blob(id TEXT PRIMARY KEY, data BLOB);
             INSERT INTO trajectory_meta VALUES ('traj-2', '442df79f-a565-400b-a774-dbeece66f1e6', 1, 1);
             INSERT INTO trajectory_metadata_blob VALUES ('main', X'');",
        )
        .unwrap();

        let make_planner_payload = |status: u64, text: &str| {
            let mut planner = Vec::new();
            pb_bytes(1, text.as_bytes(), &mut planner);
            let mut payload = Vec::new();
            pb_int(1, 15, &mut payload);
            pb_int(4, status, &mut payload);
            pb_bytes(20, &planner, &mut payload);
            payload
        };

        let partial = "看 [tasks.rs:322-330](file:///Users/wendell/.cargo/registry/";
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, metadata, step_payload, step_format)
             VALUES (0, 15, 2, X'', ?1, 0)",
            params![make_planner_payload(2, partial)],
        )
        .unwrap();

        // Initial page returns the in-flight partial reply at idx = 0.
        let page = page_for(&db_path, Direction::Tail, None, 20, None).unwrap();
        let after = page.items.last().unwrap().seq;
        let mut watch = Watch::open(db_path.clone(), after).unwrap();
        let _ = watch.updates(&db_path).unwrap();

        // Now Antigravity finishes streaming idx = 0 and marks it done (status = 3).
        let full =
            "看 [tasks.rs:322-330](file:///Users/wendell/.cargo/registry/src/tasks.rs) 完整内容";
        conn.execute(
            "UPDATE steps SET status = 3, step_payload = ?1 WHERE idx = 0",
            params![make_planner_payload(3, full)],
        )
        .unwrap();
        // Bump mtime/size so Stamp::read observes the update immediately.
        let items = watch.updates(&db_path).unwrap();
        assert!(
            items.iter().any(|item| matches!(
                &item.kind,
                TimelineKind::AssistantMessage { text } if text == full
            )),
            "expected completed reply for cursor step idx=0, got: {items:?}"
        );
    }
}
