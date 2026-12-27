//! Rebuildable person-only index. The runtime's transcript is authoritative.
//! This database is local, separate from bridge state and server traffic.

use crate::fsmode::DirBuilderExt;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, ensure};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{SearchCheckpoint, TimelineItem, Transcript, agy};
use crate::ipc::{
    SessionSearchHit, SessionSearchKind, SessionSearchReply, TimelineKind, TimelineToolDetail,
};
use crate::session::{Runtime, Session};

const DB: &str = "session-search.sqlite";
// A parser change can shift timeline ordinals without changing the file.
// Claude moved to Agentamer's reasoning slots in revision 3.
fn parser_revision(runtime: Runtime) -> u32 {
    if runtime == Runtime::Acp {
        4 // Turn-local deduplication changes the ordinals of later items.
    } else if super::content::reads(runtime) {
        3
    } else {
        2
    }
}
const TOOL_OUTPUT: usize = 512;
const TOOL_BODY: usize = 4 * 1024;
const SNIPPET: usize = 320;
/// agy Watch batches indexed per pass.
const AGY_BATCHES: usize = 16;

pub(crate) struct Index(
    pub(crate) Connection,
    #[cfg(feature = "transcript-content")] Content,
);

#[cfg(feature = "transcript-content")]
#[derive(Default)]
struct Content {
    home: PathBuf,
}

use crate::stats;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Stamp {
    path: PathBuf,
    runtime: Runtime,
    size: u64,
    modified: Option<SystemTime>,
    device: u64,
    inode: u64,
    #[serde(default)]
    incomplete: bool,
    #[serde(default)]
    parser_revision: u32,
    /// While the source is read again from zero over the rows of an earlier
    /// reading: the first `seq` this reading has not reached. Rows below it
    /// are its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rebuilding: Option<u64>,
}

impl Stamp {
    fn read(path: PathBuf, runtime: Runtime) -> io::Result<Self> {
        let meta = fs::symlink_metadata(&path)?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid transcript file",
            ));
        }
        let (device, inode) = crate::fsmode::path_identity(&path)?;
        Ok(Self {
            path,
            runtime,
            size: meta.len(),
            modified: meta.modified().ok(),
            device,
            inode,
            incomplete: false,
            parser_revision: parser_revision(runtime),
            rebuilding: None,
        })
    }

    fn same_file(&self, other: &Self) -> bool {
        self.path == other.path
            && self.runtime == other.runtime
            && self.device == other.device
            && self.inode == other.inode
            && self.parser_revision == other.parser_revision
    }
}

#[derive(Serialize, Deserialize)]
struct Cursor {
    query_key: String,
    generation: i64,
    offset: u64,
}

/// The database file in `dir`, as SQLite must get it. On Windows it takes a
/// path starting with `\\` for a network one, `\\?\C:\` too, and shares one lock
/// handle between the connections of a process. Two that take a shared lock at
/// once there can leave it held, and no later open gets past the recovery.
fn database(dir: &Path) -> io::Result<PathBuf> {
    Ok(crate::paths::without_verbatim(&dir.canonicalize()?).join(DB))
}

impl Index {
    fn new(conn: Connection, _home: &Path) -> Self {
        Self(
            conn,
            #[cfg(feature = "transcript-content")]
            Content {
                home: _home.to_owned(),
            },
        )
    }

    pub(crate) fn exists(home: &Path) -> bool {
        home.join("history").join(DB).is_file()
    }

    pub(crate) fn identity(home: &Path) -> Option<(u64, u64)> {
        let path = home.join("history").join(DB);
        let meta = fs::symlink_metadata(&path).ok()?;
        meta.is_file()
            .then(|| crate::fsmode::path_identity(&path).ok())
            .flatten()
    }

    pub(crate) fn open(home: &Path) -> anyhow::Result<Self> {
        Self::open_with_context(home, false)
    }
    pub(crate) fn open_with_context(home: &Path, observe: bool) -> anyhow::Result<Self> {
        let dir = home.join("history");
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            // Windows: the owner-only DACL is the mode, and the index
            // inherits it.
            #[cfg(windows)]
            Ok(()) => crate::win::OwnerOnly::current()?.apply(&dir)?,
            #[cfg(unix)]
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let meta = fs::symlink_metadata(&dir)?;
        ensure!(
            meta.is_dir() && crate::fsmode::private(&dir, &meta),
            "session search directory must be private"
        );
        let path = database(&dir)?;
        if let Err(error) = fs::symlink_metadata(&path)
            && error.kind() == io::ErrorKind::NotFound
        {
            // Close the private temporary file before publishing its inode.
            // Raw opens and closes of the live database can release SQLite's
            // process-scoped POSIX locks on that inode.
            let temporary = tempfile::NamedTempFile::new_in(&dir)?.into_temp_path();
            match temporary.persist_noclobber(&path) {
                Ok(()) => {}
                Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        let meta = fs::symlink_metadata(&path)?;
        ensure!(
            meta.is_file() && crate::fsmode::private(&path, &meta),
            "session search index must be private"
        );
        let mut conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(2))?;
        if meta.len() == 0 {
            conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        }
        conn.execute_batch("
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA secure_delete = ON;
            BEGIN IMMEDIATE;
            CREATE TABLE IF NOT EXISTS revision (v INTEGER NOT NULL);
            INSERT INTO revision SELECT abs(random() % 1000000000000000000) WHERE NOT EXISTS (SELECT 1 FROM revision);
            CREATE TABLE IF NOT EXISTS sources (session_id TEXT PRIMARY KEY, stamp BLOB, checkpoint BLOB);
            CREATE TABLE IF NOT EXISTS documents (
                id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, seq INTEGER NOT NULL,
                kind INTEGER NOT NULL, ts INTEGER, body TEXT NOT NULL, UNIQUE(session_id, seq)
            );
            CREATE VIRTUAL TABLE IF NOT EXISTS terms USING fts5(body, content='documents', content_rowid='id', tokenize='trigram');
            CREATE TRIGGER IF NOT EXISTS document_insert AFTER INSERT ON documents BEGIN
                INSERT INTO terms(rowid, body) VALUES (new.id, new.body);
            END;
            CREATE TRIGGER IF NOT EXISTS document_delete AFTER DELETE ON documents BEGIN
                INSERT INTO terms(terms, rowid, body) VALUES ('delete', old.id, old.body);
            END;
            CREATE TRIGGER IF NOT EXISTS document_update AFTER UPDATE OF body ON documents
                WHEN old.body IS NOT new.body BEGIN
                INSERT INTO terms(terms, rowid, body) VALUES ('delete', old.id, old.body);
                INSERT INTO terms(rowid, body) VALUES (new.id, new.body);
            END;
            COMMIT;
        ")?;
        conn.execute_batch(stats::SCHEMA)?;
        if observe
            || conn.table_exists(None, "context_observations")?
            || conn.table_exists(None, "context_keys")?
        {
            crate::context::store::initialize(&mut conn)?;
        }
        if meta.len() == 0 {
            conn.execute(
                "INSERT INTO terms(terms, rank) VALUES ('secure-delete', 1)",
                [],
            )?;
        }
        let mut index = Self::new(conn, home);
        index.compact_legacy()?;
        Ok(index)
    }

    pub(crate) fn open_read(home: &Path) -> anyhow::Result<Self> {
        let dir = home.join("history");
        let meta = fs::symlink_metadata(&dir)?;
        ensure!(
            meta.is_dir() && crate::fsmode::private(&dir, &meta),
            "session search directory must be private"
        );
        let path = database(&dir)?;
        let meta = fs::symlink_metadata(&path)?;
        ensure!(
            meta.is_file() && crate::fsmode::private(&path, &meta),
            "session search index must be private"
        );
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(std::time::Duration::from_millis(750))?;
        conn.execute_batch("PRAGMA temp_store=MEMORY")?;
        Ok(Self::new(conn, home))
    }

    pub(crate) fn remove(&mut self, ids: &[String]) -> anyhow::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.delete(ids, true)
    }

    fn delete(&mut self, ids: &[String], reclaim: bool) -> anyhow::Result<()> {
        let tx = self.0.transaction()?;
        let mut changed = false;
        for id in ids {
            changed |= clear(&tx, id)?;
            stats::forget(&tx, id)?;
            changed |= crate::context::store::forget(&tx, id)?;
        }
        if changed {
            bump(&tx)?;
        }
        if reclaim {
            let mut vacuum = tx.prepare("PRAGMA incremental_vacuum")?;
            let mut pages = vacuum.query([])?;
            while pages.next()?.is_some() {}
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn retain(&mut self, ids: &HashSet<&str>) -> anyhow::Result<()> {
        let removed = {
            let mut sql =
                String::from("SELECT session_id FROM sources UNION SELECT id FROM stat_sessions");
            if self.0.table_exists(None, "context_observations")? {
                sql.push_str(" UNION SELECT session_id FROM context_observations");
            }
            let mut stmt = self.0.prepare(&sql)?;
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .filter(|id| !ids.contains(id.as_str()))
                .collect::<Vec<_>>()
        };
        self.remove(&removed)
    }

    fn compact_legacy(&mut self) -> anyhow::Result<()> {
        let version: u32 = self
            .0
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version == 0 {
            let tx = self
                .0
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let mut changed = false;
            let mut last = i64::MIN;
            loop {
                let oversized = tx
                    .prepare_cached(
                        "SELECT id, body FROM documents
                         WHERE id > ?1 AND kind=2 AND length(CAST(body AS BLOB)) > ?2
                         ORDER BY id LIMIT 128",
                    )?
                    .query_map(params![last, TOOL_BODY as u32], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                if oversized.is_empty() {
                    break;
                }
                changed = true;
                let mut update = tx.prepare_cached("UPDATE documents SET body=?1 WHERE id=?2")?;
                for (id, body) in oversized {
                    update.execute(params![prefix(&body, TOOL_BODY), id])?;
                    last = id;
                }
            }
            if changed {
                tx.execute("INSERT INTO terms(terms) VALUES ('optimize')", [])?;
                bump(&tx)?;
            }
            tx.pragma_update(None, "user_version", 1)?;
            tx.commit()?;
        }
        if version < 2 {
            // Agentamer H6 checks wider JSONL edges: a cursor from an older
            // reader is never resumed. Every source rebuilds from zero, once.
            let tx = self
                .0
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let ids = tx
                .prepare("SELECT session_id FROM sources")?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut changed = false;
            for id in &ids {
                changed |= clear(&tx, id)?;
            }
            if changed {
                bump(&tx)?;
            }
            tx.pragma_update(None, "user_version", 2)?;
            tx.commit()?;
        }
        let mode: u32 = self
            .0
            .pragma_query_value(None, "auto_vacuum", |row| row.get(0))?;
        if mode == 0 {
            self.0.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
            self.0.execute_batch("VACUUM")?;
        }
        Ok(())
    }

    pub(crate) fn refresh_one(&mut self, session: &Session) -> anyhow::Result<(bool, bool)> {
        let tx = self.0.transaction()?;
        stats::session(&tx, session)?;
        let Some(path) = super::path(session) else {
            let changed = clear(&tx, &session.session_id)?;
            if changed {
                bump(&tx)?;
            }
            tx.commit()?;
            return Ok((changed, false));
        };
        let mut stamp = match Stamp::read(path, session.runtime) {
            Ok(stamp) => stamp,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
                ) =>
            {
                let changed = clear(&tx, &session.session_id)?;
                if changed {
                    bump(&tx)?;
                }
                tx.commit()?;
                return Ok((changed, false));
            }
            Err(_) => {
                tx.commit()?;
                return Ok((false, false));
            }
        };
        let (changed, more) = index_source(
            &tx,
            session,
            &mut stamp,
            #[cfg(feature = "transcript-content")]
            &mut self.1,
            true,
        )?;
        if changed {
            bump(&tx)?;
        }
        tx.commit()?;
        Ok((changed, more))
    }

    pub(crate) fn search(
        &self,
        query: &str,
        committee: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
        sessions: &HashMap<&str, bool>,
    ) -> anyhow::Result<SessionSearchReply> {
        let query = query.trim();
        ensure!(
            !query.is_empty() && query.len() <= 512 && !query.contains('\0'),
            "query must have 1–512 bytes"
        );
        // Read ranking and revision from the same committed snapshot.
        let conn = self.0.unchecked_transaction()?;
        let generation = conn.query_row("SELECT v FROM revision", [], |row| row.get(0))?;
        let mut members: Vec<_> = sessions.keys().copied().collect();
        members.sort_unstable();
        let query_key = hex::encode(Sha256::digest(serde_json::to_vec(&(
            query, committee, members,
        ))?));
        let offset = match cursor {
            Some(cursor) => {
                let cursor: Cursor =
                    serde_json::from_str(cursor).context("invalid session search cursor")?;
                ensure!(
                    cursor.generation == generation && cursor.query_key == query_key,
                    "the session search changed; start at the first page"
                );
                cursor.offset
            }
            None => 0,
        };
        // The caller supplies current committee membership and liveness. A
        // temp table keeps filtered pagination and totals inside SQLite.
        conn.execute_batch("CREATE TEMP TABLE IF NOT EXISTS visible(session_id TEXT PRIMARY KEY, live INTEGER); DELETE FROM visible;")?;
        {
            let mut insert = conn.prepare("INSERT INTO visible VALUES (?1, ?2)")?;
            for (id, live) in sessions {
                insert.execute(params![id, live])?;
            }
        }
        let trigram = query.chars().count() >= 3;
        let (sql, needle) = if trigram {
            (
                "SELECT d.session_id, d.seq, d.kind, d.ts, d.body, v.live
              FROM terms JOIN documents d ON d.id = terms.rowid JOIN visible v USING(session_id)
              WHERE terms MATCH ?1 ORDER BY bm25(terms), d.ts DESC, d.id DESC LIMIT ?2 OFFSET ?3",
                format!("\"{}\"", query.replace('"', "\"\"")),
            )
        } else {
            // FTS5's trigram MATCH cannot represent one or two characters.
            // Scan the derived text for those queries, including short CJK.
            (
                "SELECT d.session_id, d.seq, d.kind, d.ts, d.body, v.live
              FROM documents d JOIN visible v USING(session_id)
              WHERE instr(lower(d.body), lower(?1)) > 0
              ORDER BY d.ts DESC, d.id DESC LIMIT ?2 OFFSET ?3",
                query.to_owned(),
            )
        };
        let mut stmt = conn.prepare(sql)?;
        let mut rows = stmt.query(params![needle, (limit + 1) as i64, i64::try_from(offset)?])?;
        let mut hits = Vec::new();
        let mut has_more = false;
        while let Some(row) = rows.next()? {
            if hits.len() == limit {
                has_more = true;
                break;
            }
            let body: String = row.get(4)?;
            let ts: Option<i64> = row.get(3)?;
            hits.push(SessionSearchHit {
                session_id: row.get(0)?,
                seq: u64::try_from(row.get::<_, i64>(1)?)?,
                kind: match row.get::<_, u8>(2)? {
                    0 => SessionSearchKind::UserMessage,
                    1 => SessionSearchKind::AssistantMessage,
                    _ => SessionSearchKind::ToolCall,
                },
                snippet: snippet(&body, query),
                ts: ts.and_then(DateTime::<Utc>::from_timestamp_millis),
                live: row.get(5)?,
            });
        }
        let next_cursor = has_more
            .then(|| {
                serde_json::to_string(&Cursor {
                    query_key,
                    generation,
                    offset: offset + hits.len() as u64,
                })
            })
            .transpose()?;
        Ok(SessionSearchReply {
            hits,
            next_cursor,
            indexing: false,
            progress: None,
        })
    }
}

fn bump(tx: &Transaction<'_>) -> anyhow::Result<()> {
    tx.execute("UPDATE revision SET v=v+1", [])?;
    Ok(())
}

fn clear(tx: &Transaction<'_>, id: &str) -> anyhow::Result<bool> {
    let deleted = tx.execute("DELETE FROM documents WHERE session_id=?1", [id])?;
    let source = tx.execute("DELETE FROM sources WHERE session_id=?1", [id])?;
    stats::invalidate_source(tx, id)?;
    Ok(deleted != 0 || source != 0)
}

/// Forget how far `id` was read, to read it again from zero. Its rows stay
/// until [`write_rows`] has compared them: taking a row out of the search
/// terms leaves no trace of it, which costs far more than reading it again.
/// Returns whether anything was indexed, and where the rebuild starts.
fn restart(tx: &Transaction<'_>, id: &str) -> anyhow::Result<(bool, Option<u64>)> {
    let rows: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM documents WHERE session_id=?1)",
        [id],
        |row| row.get(0),
    )?;
    let source = tx.execute("DELETE FROM sources WHERE session_id=?1", [id])?;
    stats::invalidate_source(tx, id)?;
    Ok((rows || source != 0, rows.then_some(0)))
}

/// What the index keeps of an item: kind, time and body.
type Row = (u8, Option<i64>, String);

/// Write what a pass read, by `seq`. `None` is an item without a row. In a
/// rebuild, also remove the earlier rows this reading does not have. It is
/// over once the source is `done`.
fn write_rows(
    tx: &Transaction<'_>,
    id: &str,
    rows: BTreeMap<u64, Option<Row>>,
    rebuilding: &mut Option<u64>,
    done: bool,
) -> anyhow::Result<bool> {
    let mut insert = tx.prepare_cached(
        "INSERT INTO documents(session_id,seq,kind,ts,body) VALUES (?1,?2,?3,?4,?5)
        ON CONFLICT(session_id,seq) DO UPDATE SET body=excluded.body, ts=excluded.ts, kind=excluded.kind
        WHERE body IS NOT excluded.body OR ts IS NOT excluded.ts OR kind IS NOT excluded.kind",
    )?;
    let mut remove =
        tx.prepare_cached("DELETE FROM documents WHERE session_id=?1 AND seq>=?2 AND seq<?3")?;
    let mut changed = false;
    for (seq, row) in rows {
        if let Some(next) = rebuilding
            && seq >= *next
        {
            let end = if row.is_some() { seq } else { seq + 1 };
            if *next < end {
                changed |=
                    remove.execute(params![id, i64::try_from(*next)?, i64::try_from(end)?])? != 0;
            }
            *next = seq + 1;
        }
        if let Some((kind, ts, body)) = row {
            changed |= insert.execute(params![id, i64::try_from(seq)?, kind, ts, body])? != 0;
        }
    }
    if done && let Some(next) = rebuilding.take() {
        changed |= remove.execute(params![id, i64::try_from(next)?, i64::MAX])? != 0;
    }
    Ok(changed)
}

fn remember(
    tx: &Transaction<'_>,
    id: &str,
    stamp: &Stamp,
    checkpoint: &impl Serialize,
) -> anyhow::Result<()> {
    tx.execute(
        "INSERT OR REPLACE INTO sources VALUES (?1, ?2, ?3)",
        params![
            id,
            serde_json::to_vec(stamp)?,
            serde_json::to_vec(checkpoint)?
        ],
    )?;
    Ok(())
}

fn index_source(
    tx: &Transaction<'_>,
    session: &Session,
    stamp: &mut Stamp,
    #[cfg(feature = "transcript-content")] content: &mut Content,
    rebuild: bool,
) -> anyhow::Result<(bool, bool)> {
    let id = session.session_id.as_str();
    let previous: Option<(Vec<u8>, Vec<u8>)> = tx
        .query_row(
            "SELECT stamp, checkpoint FROM sources WHERE session_id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let prior = previous.as_ref().and_then(|(meta, checkpoint)| {
        serde_json::from_slice::<Stamp>(meta)
            .ok()
            .map(|meta| (meta, checkpoint.as_slice()))
    });
    if stamp.runtime != Runtime::Agy && prior.as_ref().is_some_and(|(old, _)| old == stamp) {
        return Ok((false, false));
    }
    let mut rebuilding = prior.as_ref().and_then(|(old, _)| old.rebuilding);
    // The last state of each item in this pass: a tool call and its result
    // write one row once.
    let mut rows = BTreeMap::new();
    let put = |rows: &mut BTreeMap<u64, Option<Row>>, item: &TimelineItem| {
        let row = text(&item.kind)
            .map(|(kind, body)| (kind, item.ts.map(|t| t.timestamp_millis()), body));
        rows.insert(item.seq, row);
    };
    let changed;
    let state: Option<Vec<u8>> = tx
        .query_row("SELECT state FROM stat_scans WHERE id=?1", [id], |row| {
            row.get(0)
        })
        .optional()?;
    let mut scan: stats::Scan = state
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()?
        .unwrap_or_default();
    let mut reset = false;
    let mut more = false;
    // agy has no search without transcript content.
    if stamp.runtime == Runtime::Agy && !cfg!(feature = "transcript-content") {
        return Ok((clear(tx, id)?, false));
    }
    if stamp.runtime == Runtime::Agy {
        let mut watch = match prior
            .filter(|(old, _)| old.same_file(stamp))
            .and_then(|(_, checkpoint)| serde_json::from_slice::<agy::Watch>(checkpoint).ok())
        {
            Some(watch) => watch,
            None => {
                let Ok(watch) = agy::Watch::open(stamp.path.clone(), 0) else {
                    return Ok((clear(tx, id)?, false));
                };
                (reset, rebuilding) = restart(tx, id)?;
                scan = stats::Scan::default();
                watch
            }
        };
        let mut retry_reset = true;
        let mut busy = false;
        let mut batches = 0;
        loop {
            let (items, continuing) = match watch.index_batch(&stamp.path) {
                Ok(batch) => batch,
                Err(agy::Error::Reset) if retry_reset => {
                    retry_reset = false;
                    let (indexed, from) = restart(tx, id)?;
                    reset |= indexed;
                    rebuilding = from;
                    rows.clear();
                    scan = stats::Scan::default();
                    let Ok(new) = agy::Watch::open(stamp.path.clone(), 0) else {
                        return Ok((reset, false));
                    };
                    watch = new;
                    continue;
                }
                Err(agy::Error::Busy) => {
                    busy = true;
                    break;
                }
                Err(_) => return Ok((clear(tx, id)?, false)),
            };
            for item in items {
                scan.timeline(tx, id, &item)?;
                put(&mut rows, &item);
            }
            more = continuing;
            // Like the JSONL chunks, publish about a thousand rows a pass.
            // The follow's step cache lasts only for the pass.
            batches += 1;
            if !more || batches == AGY_BATCHES {
                break;
            }
        }
        let before = rebuilding;
        changed = write_rows(tx, id, rows, &mut rebuilding, !more && !busy)?;
        stamp.rebuilding = rebuilding;
        let checkpoint = serde_json::to_vec(&watch)?;
        if reset
            || rebuilding != before
            || previous.as_ref().is_none_or(|(_, old)| *old != checkpoint)
        {
            if let Ok(usage) = agy::usage(&stamp.path, &mut scan.agy_usage) {
                for usage in usage {
                    scan.usage(tx, id, usage)?;
                }
            }

            tx.execute(
                "INSERT OR REPLACE INTO sources VALUES (?1,?2,?3)",
                params![id, serde_json::to_vec(stamp)?, checkpoint],
            )?;
        }
    } else {
        let Ok(mut transcript) = Transcript::open(stamp.path.clone(), stamp.runtime) else {
            return Ok((clear(tx, id)?, false));
        };
        // Select the source before resuming the cursor bound to it. A
        // transcript has no search without `transcript-content`.
        #[cfg(feature = "transcript-content")]
        transcript.enable_content(&content.home, session, false);
        #[cfg(not(feature = "transcript-content"))]
        if transcript.content_driven() {
            return Ok((clear(tx, id)?, false));
        }
        let saved = prior.filter(|(old, _)| old.same_file(stamp));
        let resumed = match saved.and_then(|(old, checkpoint)| {
            let checkpoint = serde_json::from_slice::<SearchCheckpoint>(checkpoint).ok()?;
            Some((old, checkpoint))
        }) {
            // Claude Code gives an idle session's file a new time every hour
            // and writes nothing. The bytes at the bookmark vouch for the
            // file, as they do when it has grown.
            Some((old, checkpoint)) if old.size == stamp.size && !old.incomplete => {
                let same = transcript.resume_search(checkpoint).unwrap_or(false);
                if same {
                    tx.execute(
                        "UPDATE sources SET stamp=?2 WHERE session_id=?1",
                        params![id, serde_json::to_vec(stamp)?],
                    )?;
                    return Ok((false, false));
                }
                false
            }
            Some((old, checkpoint))
                if old.size < stamp.size
                    || (old.size == stamp.size && old.modified == stamp.modified) =>
            {
                transcript.resume_search(checkpoint).unwrap_or(false)
            }
            _ => false,
        };
        if !resumed {
            (reset, rebuilding) = restart(tx, id)?;
            scan = stats::Scan::default();
        }
        transcript.with_usage();
        // Publish a giant JSONL in chunks. If a physical record spans the
        // boundary, extend just far enough to make progress on that record.
        const CHUNK: u64 = 4 * 1024 * 1024;
        let length = stamp.size.min(transcript.snapshot_len()?);
        let start = transcript.offset;
        let mut end = length.min(start + CHUNK);
        loop {
            loop {
                let change = match transcript.next(end) {
                    Ok(Some(change)) => change,
                    Ok(None) => break,
                    // The source changed under its cursor: forget how far it was read
                    // and rebuild once from zero, bounded like any pass. Empty is not
                    // exhausted; a second failure leaves the source unavailable.
                    Err(_) if transcript.content_driven() => {
                        if !rebuild {
                            return Ok((clear(tx, id)?, false));
                        }
                        restart(tx, id)?;
                        let (_, more) = index_source(
                            tx,
                            session,
                            stamp,
                            #[cfg(feature = "transcript-content")]
                            content,
                            false,
                        )?;
                        return Ok((true, more));
                    }
                    Err(error) => return Err(error.into()),
                };
                scan.timeline(tx, id, &change.item)?;
                put(&mut rows, &change.item);
            }
            if let Some(usage) = transcript.usage.as_mut() {
                for usage in usage.drain(..) {
                    scan.usage(tx, id, usage)?;
                }
            }
            if end == length || transcript.offset - transcript.record.len() as u64 > start {
                break;
            }
            end = length.min(end + CHUNK);
        }
        // Agentamer pages end at a record and leave a partial line unread.
        more = if transcript.content_driven() {
            end <= transcript.offset && transcript.offset < length
        } else {
            end < length
        };
        changed = write_rows(tx, id, rows, &mut rebuilding, !more)?;
        stamp.incomplete = more;
        stamp.rebuilding = rebuilding;
        remember(tx, id, stamp, &transcript.search_checkpoint()?)?;
    }
    tx.execute(
        "INSERT INTO stat_scans VALUES (?1,?2) ON CONFLICT(id) DO UPDATE SET state=excluded.state WHERE state IS NOT excluded.state",
        params![id, serde_json::to_vec(&scan)?],
    )?;
    Ok((changed || reset, more))
}

pub(super) fn text(kind: &TimelineKind) -> Option<(u8, String)> {
    match kind {
        TimelineKind::UserMessage { text } => Some((0, text.clone())),
        TimelineKind::AssistantMessage { text } => Some((1, text.clone())),
        TimelineKind::ToolCall {
            name,
            detail,
            output,
            ..
        } => {
            let mut parts = vec![name.as_str()];
            let mut selected_output = output.as_deref();
            match detail {
                TimelineToolDetail::Shell {
                    command,
                    cwd,
                    output,
                    ..
                } => {
                    parts.push(command);
                    parts.extend(cwd.as_deref());
                    selected_output = output.as_deref().or(selected_output);
                }
                TimelineToolDetail::Read { path }
                | TimelineToolDetail::Write { path }
                | TimelineToolDetail::Edit { path, .. } => parts.push(path),
                TimelineToolDetail::Search { query } => parts.push(query),
                TimelineToolDetail::Fetch { url } => parts.push(url),
                TimelineToolDetail::SubAgent { description } => parts.push(description),
                TimelineToolDetail::Other { summary } => parts.push(summary),
            }
            parts.extend(selected_output.map(|text| prefix(text, TOOL_OUTPUT)));
            let mut body = parts.join("\n");
            body.truncate(body.floor_char_boundary(TOOL_BODY.min(body.len())));
            Some((2, body))
        }
        _ => None,
    }
}

fn prefix(text: &str, max: usize) -> &str {
    &text[..text.floor_char_boundary(max.min(text.len()))]
}

fn snippet(body: &str, needle: &str) -> String {
    let lower = body.to_lowercase();
    let position = lower.find(&needle.to_lowercase()).unwrap_or(0);
    let original = body
        .char_indices()
        .scan(0, |at, (original, ch)| {
            let first = *at;
            *at += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
            Some((first, original))
        })
        .take_while(|(lowered, _)| *lowered <= position)
        .last()
        .map_or(0, |(_, at)| at);
    let start = body.floor_char_boundary(original.saturating_sub(70));
    let part = prefix(&body[start..], SNIPPET);
    let clean: String = part
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    format!(
        "{}{clean}{}",
        if start == 0 { "" } else { "…" },
        if start + part.len() == body.len() {
            ""
        } else {
            "…"
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_body_limit_preserves_utf8_and_leaves_messages_intact() {
        let long = format!("{}tailmarker", "界".repeat(2_000));
        let (_, body) = text(&TimelineKind::ToolCall {
            call_id: "call".into(),
            name: "sh".into(),
            status: crate::ipc::TimelineToolStatus::Completed,
            output: None,
            detail: TimelineToolDetail::Shell {
                command: long.clone(),
                cwd: None,
                output: None,
                exit_code: None,
            },
        })
        .unwrap();
        assert_eq!(body, format!("sh\n{}", "界".repeat(1364)));
        assert_eq!(
            text(&TimelineKind::AssistantMessage { text: long.clone() })
                .unwrap()
                .1,
            long
        );
    }

    /// SQLite reads `\\?\C:\` as a network path and then locks unsafely
    /// between threads; see [`database`].
    #[test]
    fn sqlite_never_takes_the_local_index_for_a_network_file() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        for index in [Index::open(home.path())?, Index::open_read(home.path())?] {
            let path = index.0.path().context("the index is a file")?;
            assert!(!path.starts_with(r"\\"), "{path}");
        }
        Ok(())
    }

    #[test]
    fn legacy_tool_hits_are_compacted_and_expired_pages_reclaimed() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let index = Index::open(home.path())?;
        assert_eq!(
            index
                .0
                .pragma_query_value(None, "auto_vacuum", |row| row.get::<_, u32>(0))?,
            2
        );
        index.0.execute_batch(
            "PRAGMA journal_mode=DELETE; PRAGMA auto_vacuum=NONE; VACUUM; PRAGMA user_version=0;",
        )?;
        let body = format!("leading marker {} trailing marker", "界".repeat(100_000));
        index.0.execute(
            "INSERT INTO documents(session_id,seq,kind,body) VALUES ('keep',1,2,?1)",
            [&body],
        )?;
        index.0.execute(
            "INSERT INTO documents(session_id,seq,kind,body) VALUES ('expired',1,1,?1)",
            [&body],
        )?;
        index.0.execute(
            "INSERT INTO sources(session_id) VALUES ('expired'), ('trigger')",
            [],
        )?;
        let count_pages = |index: &Index| {
            index
                .0
                .pragma_query_value(None, "page_count", |row| row.get::<_, i64>(0))
        };
        let legacy_pages = count_pages(&index)?;
        drop(index);

        let mut index = Index::open(home.path())?;
        assert_eq!(
            index
                .0
                .pragma_query_value(None, "auto_vacuum", |row| row.get::<_, u32>(0))?,
            2
        );
        let hits = |index: &Index, query| -> anyhow::Result<usize> {
            Ok(index
                .search(query, None, None, 5, &HashMap::from([("keep", false)]))?
                .hits
                .len())
        };
        assert_eq!(hits(&index, "leading marker")?, 1);
        assert_eq!(hits(&index, "trailing marker")?, 0);
        // The H6 migration rebuilds every indexed source, so the expired
        // one's rows went before the vacuum reclaimed their pages.
        let migrated_pages = count_pages(&index)?;
        assert!(migrated_pages + 20 < legacy_pages);
        index.retain(&HashSet::from(["keep"]))?;
        assert!(count_pages(&index)? <= migrated_pages);
        Ok(())
    }

    // Claude has no search without transcript content.
    #[cfg(feature = "transcript-content")]
    #[test]
    fn a_reader_sees_committed_hits_before_one_large_transcript_finishes() -> anyhow::Result<()> {
        use std::io::Write;
        let home = tempfile::tempdir()?;
        let file = home.path().join("source.jsonl");
        let mut transcript = fs::File::create(&file)?;
        writeln!(
            transcript,
            "{}",
            serde_json::json!({"type":"user","message":{"content":"first indexed prompt"}})
        )?;
        let ignored = serde_json::json!({"type":"user","isMeta":true,"message":{"content":"x".repeat(128 * 1024)}}).to_string();
        // Past one Agentamer page, which holds at least one 8 MiB record.
        for _ in 0..72 {
            writeln!(transcript, "{ignored}")?;
        }
        writeln!(
            transcript,
            "{}",
            serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":"last indexed reply"}]}})
        )?;
        let session = claude_session(home.path(), &file)?;
        let mut writer = Index::open(home.path())?;
        assert_eq!(writer.refresh_one(&session)?, (true, true));
        let reader = Index::open_read(home.path())?;
        let visible = HashMap::from([("archive", false)]);
        assert_eq!(
            reader
                .search("first indexed", None, None, 5, &visible)?
                .hits
                .len(),
            1
        );
        assert!(
            reader
                .search("last indexed", None, None, 5, &visible)?
                .hits
                .is_empty()
        );
        assert_eq!(writer.refresh_one(&session)?, (true, false));
        assert_eq!(
            reader
                .search("last indexed", None, None, 5, &visible)?
                .hits
                .len(),
            1
        );
        assert_eq!(writer.refresh_one(&session)?, (false, false));

        // The file still matches, but its old parser could have assigned
        // different ordinals. A pre-revision stamp must restart the scan.
        let stamp: Vec<u8> = writer.0.query_row(
            "SELECT stamp FROM sources WHERE session_id = 'archive'",
            [],
            |row| row.get(0),
        )?;
        let mut legacy: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(&stamp)?;
        assert!(legacy.remove("parser_revision").is_some());
        writer.0.execute(
            "UPDATE sources SET stamp = ?1 WHERE session_id = 'archive'",
            [serde_json::to_vec(&legacy)?],
        )?;
        assert_eq!(writer.refresh_one(&session)?, (true, true));
        // The same rows came back, so the rest of the scan writes none.
        assert_eq!(writer.refresh_one(&session)?, (false, false));
        assert_eq!(rows(&writer)?.len(), 2);
        Ok(())
    }

    #[cfg(feature = "transcript-content")]
    fn claude_session(home: &Path, file: &Path) -> anyhow::Result<Session> {
        Ok(Session {
            incarnation: 1,
            session_id: "archive".into(),
            runtime: Runtime::Claude,
            agent: "operator".parse()?,
            agent_source: crate::agent::AgentSource::Session,
            cwd: home.into(),
            git_root: None,
            branch: None,
            inferred_committee: None,
            committee_source: None,
            joined_committee: None,
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: Some(file.to_string_lossy().into_owned()),
            state: crate::session::SessionState::Ended,
            started_at: Utc::now(),
            last_seen: Utc::now(),
            socket_ok: None,
        })
    }

    #[cfg(feature = "transcript-content")]
    fn said(text: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type":"user","message":{"content":text}})
        )
    }

    /// Each row's id and body. A row that was taken out and put back has
    /// another id.
    #[cfg(feature = "transcript-content")]
    fn rows(index: &Index) -> anyhow::Result<Vec<(i64, String)>> {
        Ok(index
            .0
            .prepare("SELECT id, body FROM documents ORDER BY seq")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Give `file` another time and leave its bytes.
    #[cfg(feature = "transcript-content")]
    fn touch(file: &Path) -> anyhow::Result<()> {
        let file = fs::OpenOptions::new().append(true).open(file)?;
        file.set_modified(SystemTime::now() + std::time::Duration::from_secs(5))?;
        Ok(())
    }

    /// Claude Code gives an idle session's file a new time every hour. The
    /// index took out all its rows and read it again from zero, which kept a
    /// core busy for 14 minutes on a 146 MB transcript.
    #[cfg(feature = "transcript-content")]
    #[test]
    fn a_new_file_time_alone_does_not_start_a_source_over() -> anyhow::Result<()> {
        use std::io::Write;
        let home = tempfile::tempdir()?;
        let file = home.path().join("source.jsonl");
        fs::write(&file, said("first prompt") + &said("second prompt"))?;
        let session = claude_session(home.path(), &file)?;
        let mut index = Index::open(home.path())?;
        assert_eq!(index.refresh_one(&session)?, (true, false));
        let before = rows(&index)?;
        assert_eq!(before.len(), 2);

        touch(&file)?;
        assert_eq!(index.refresh_one(&session)?, (false, false));
        assert_eq!(rows(&index)?, before);
        // The new time is noted: what is appended next is read from there.
        fs::OpenOptions::new()
            .append(true)
            .open(&file)?
            .write_all(said("third prompt").as_bytes())?;
        assert_eq!(index.refresh_one(&session)?, (true, false));
        let after = rows(&index)?;
        assert_eq!(after[..2], before);
        assert_eq!(after.len(), 3);

        // Other bytes at the bookmark are another file.
        fs::write(
            &file,
            said("first prompt") + &said("second prompt") + &said("other prompt"),
        )?;
        touch(&file)?;
        assert_eq!(index.refresh_one(&session)?, (true, false));
        let rewritten = rows(&index)?;
        assert_eq!(rewritten[..2], before);
        assert_eq!(rewritten[2].1, "other prompt");
        Ok(())
    }

    /// A transcript read again from zero, over several passes, keeps the rows
    /// that did not change and loses those it no longer has.
    #[cfg(feature = "transcript-content")]
    #[test]
    fn a_rebuild_writes_only_what_differs() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let file = home.path().join("source.jsonl");
        let ignored = serde_json::json!({"type":"user","isMeta":true,"message":{"content":"x".repeat(128 * 1024)}}).to_string() + "\n";
        // More than one pass.
        let filler = ignored.repeat(72);
        fs::write(
            &file,
            said("kept early")
                + &said("changed words")
                + &filler
                + &said("kept late")
                + &said("removed words")
                + &said("removed as well"),
        )?;
        let session = claude_session(home.path(), &file)?;
        let mut index = Index::open(home.path())?;
        while index.refresh_one(&session)?.1 {}
        let before = rows(&index)?;
        assert_eq!(before.len(), 5);

        fs::write(
            &file,
            said("kept early") + &said("replaced words") + &filler + &said("kept late"),
        )?;
        // Until the rebuild gets there, a later row can still be found.
        assert_eq!(index.refresh_one(&session)?, (true, true));
        assert_eq!(rows(&index)?.len(), 5);
        while index.refresh_one(&session)?.1 {}
        let after = rows(&index)?;
        assert_eq!(after.len(), 3);
        assert_eq!(after[0], before[0]);
        assert_eq!(after[1], (before[1].0, "replaced words".into()));
        assert_eq!(after[2], before[2]);
        assert_eq!(index.refresh_one(&session)?, (false, false));

        // The search terms went with their rows.
        index.0.execute(
            "INSERT INTO terms(terms, rank) VALUES ('integrity-check', 1)",
            [],
        )?;
        let visible = HashMap::from([("archive", false)]);
        for (query, hits) in [("changed", 0), ("removed", 0), ("replaced", 1), ("kept", 2)] {
            let found = index.search(query, None, None, 5, &visible)?.hits.len();
            assert_eq!(found, hits, "{query}");
        }

        // A source that is gone takes all its rows with it.
        fs::remove_file(&file)?;
        assert_eq!(index.refresh_one(&session)?, (true, false));
        assert!(rows(&index)?.is_empty());
        Ok(())
    }

    /// Indexes written before Agentamer H6 rebuild once from zero.
    #[test]
    fn an_index_from_before_h6_rebuilds_every_source_once() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let index = Index::open(home.path())?;
        index
            .0
            .execute("INSERT INTO sources VALUES ('old', x'7b7d', x'7b7d')", [])?;
        index.0.execute(
            "INSERT INTO documents(session_id,seq,kind,ts,body) VALUES ('old',1,0,NULL,'stale words')",
            [],
        )?;
        index.0.pragma_update(None, "user_version", 1)?;
        drop(index);
        let index = Index::open(home.path())?;
        let left: i64 = index.0.query_row(
            "SELECT (SELECT count(*) FROM sources) + (SELECT count(*) FROM documents)",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(left, 0);
        let version: u32 = index
            .0
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        assert_eq!(version, 2);
        Ok(())
    }
}
