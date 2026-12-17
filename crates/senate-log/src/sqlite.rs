//! The embedded on-disk store, for developer machines.
//!
//! A [`SqliteStore`] is one SQLite file (`sqlite:<path>` in
//! [`connect`](crate::connect)), bundled with the crate so a developer needs
//! no database server. It keeps the whole stored [`Event`] as a JSON `envelope` next to the scalar columns
//! that are keyed or indexed.
//!
//! # Blocking calls
//!
//! SQLite's API blocks, so every call runs on tokio's blocking pool
//! ([`tokio::task::spawn_blocking`]) over one connection behind a mutex.
//! Seq assignment happens in an `IMMEDIATE` transaction, so it stays gapless
//! and correct even when a second process opens the same file.
//!
//! # Search
//!
//! Search is a plain substring match, not an index: the committee's events
//! are scanned newest first and kept when every term of the query occurs in
//! the body, compared exactly as [`matches_terms`] does (case-insensitive,
//! any language). There are no near matches.
//!
//! # Schema versions
//!
//! `PRAGMA user_version` counts the migrations applied; opening a file runs
//! the ones after it, in one transaction each.

use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;
use std::{fs, io, path::Path};

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, SubsecRound, Utc};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use senate_core::api::Heartbeat;
use senate_core::hub::{matches_terms, search_terms};
use senate_core::{Appended, CommitteeId, Event, EventId, MirrorRef, NewEvent, SenatorName, Seq};
use tokio::sync::{OwnedMutexGuard, oneshot};

use crate::error::LogError;
use crate::foreign;
use crate::store::{CursorOwner, HeartbeatRecord, LogStore, check_storable, mint_epoch, now};

/// One schema step: SQL, or the conversion of a log written when senators
/// were paths ([`crate::flatten`]).
enum Step {
    Sql(&'static str),
    FlatNames,
}

/// Migrations, in order. Index `n` takes the file from version `n` to `n + 1`.
const MIGRATIONS: &[Step] = &[
    Step::Sql(include_str!("../migrations-sqlite/0001_init.sql")),
    Step::FlatNames,
    Step::Sql(include_str!("../migrations-sqlite/0003_registry.sql")),
    Step::Sql(include_str!(
        "../migrations-sqlite/0004_webhook_receipts.sql"
    )),
];

/// The suffix of the copy a file is saved to before its names are
/// converted: `log.db.pre-flat-names`.
pub const PRE_FLAT_NAMES: &str = "pre-flat-names";

/// A [`LogStore`] over one SQLite file.
#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Option<Connection>>>,
    access: Access,
}

#[derive(Clone)]
enum Access {
    // Clones share a slot, including for a private :memory: connection.
    Raw(Arc<tokio::sync::Mutex<Option<SqliteFile>>>),
    Engine(Weak<EngineLock>),
}

struct EngineLock {
    _file: Option<fs::File>,
    _slot: OwnedMutexGuard<Option<SqliteFile>>,
    // Drop last so a waiter can immediately claim both locks.
    _released: oneshot::Sender<()>,
}

/// Exclusive server ownership. Dropping the lease retires the engine's
/// handles without closing the embedding's original store.
pub struct EngineLease {
    store: Arc<SqliteStore>,
    owner: Arc<EngineLock>,
    released: oneshot::Receiver<()>,
}

impl EngineLease {
    /// A handle valid only while this server owns the database.
    pub fn store(&self) -> Arc<dyn LogStore> {
        self.store.clone()
    }

    /// Also wait for SQLite work whose async caller was cancelled.
    pub async fn release(self) {
        drop(self.owner);
        let _ = self.released.await;
    }
}

fn engine_busy() -> LogError {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "SQLite log already owned by another Senate server",
    )
    .into()
}

// SQLite derives Unix sidecar permissions from the database. Reserve
// the name privately before SQLite writes anything, including backups.
fn reserve(path: &Path) -> std::io::Result<bool> {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.write(true).create_new(true).open(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

// SQLite owns process-wide POSIX locks on the database and shared memory.
// Even closing an unrelated descriptor for either inode loses those locks.
// Inspect and tighten by path only, including when another store is live.
#[cfg(unix)]
#[allow(unsafe_code)]
fn validate_owner(meta: &fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "SQLite file has a different owner",
        ));
    }
    if meta.nlink() != 1 {
        return Err(io::Error::other("expected one link to SQLite file"));
    }
    Ok(())
}

fn checked_metadata(path: &Path) -> io::Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular SQLite file",
        ));
    }
    #[cfg(unix)]
    validate_owner(&meta)?;
    Ok(meta)
}

struct SqliteFile {
    path: std::path::PathBuf,
    before: Option<fs::Metadata>,
}

fn check_files(path: &Path) -> io::Result<Vec<SqliteFile>> {
    let mut files = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let path = std::path::PathBuf::from(name);
        let before = match checked_metadata(&path) {
            Ok(meta) => Some(meta),
            Err(e) if !suffix.is_empty() && e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        files.push(SqliteFile { path, before });
    }
    Ok(files)
}

#[cfg(unix)]
fn identity(meta: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

impl SqliteFile {
    // Never open the primary or SHM for locking. Keep the empty lock file
    // between runs: unlinking it would let two owners lock different inodes.
    fn lock_engine(&self) -> Result<fs::File, LogError> {
        self.verify()?;
        let mut name = self.path.as_os_str().to_owned();
        name.push(".senate-engine.lock");
        let path = Path::new(&name);
        reserve(path)?;
        let before = checked_metadata(path)?;
        if before.len() != 0 {
            return Err(io::Error::other("expected empty SQLite engine lock file").into());
        }
        let mut options = fs::OpenOptions::new();
        options.write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            Self::require_private(Some(&before))?;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options.open(path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Err(engine_busy()),
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        #[cfg(unix)]
        if identity(&before) != identity(&file.metadata()?)
            || identity(&before) != identity(&checked_metadata(path)?)
        {
            return Err(io::Error::other("SQLite engine lock file replaced").into());
        }
        self.verify()?;
        Ok(file)
    }

    #[cfg(unix)]
    fn same_file(&self, other: &Self) -> bool {
        self.before.as_ref().map(identity) == other.before.as_ref().map(identity)
    }

    fn verify(&self) -> io::Result<Option<fs::Metadata>> {
        let meta = match checked_metadata(&self.path) {
            Ok(meta) => Some(meta),
            Err(e) if self.before.is_none() && e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        #[cfg(unix)]
        if self.before.as_ref().map(identity) != meta.as_ref().map(identity) {
            return Err(io::Error::other("SQLite file replaced during open"));
        }
        Ok(meta)
    }

    #[cfg(unix)]
    fn require_private(meta: Option<&fs::Metadata>) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        if meta.is_some_and(|m| m.mode() & 0o777 != 0o600) {
            return Err(io::Error::other("expected private SQLite sidecar"));
        }
        Ok(())
    }

    fn tighten(&self) -> io::Result<()> {
        let Some(meta) = self.verify()? else {
            return Ok(());
        };
        #[cfg(not(unix))]
        let _ = meta;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.mode() & 0o077 != 0 {
                chmod_private(&self.path)?;
                let after = checked_metadata(&self.path)?;
                if identity(&after) != identity(&meta) || after.mode() & 0o777 != 0o600 {
                    return Err(io::Error::other(
                        "SQLite file changed during permission repair",
                    ));
                }
            }
        }
        #[cfg(not(unix))]
        let _ = meta;
        Ok(())
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn chmod_private(path: &Path) -> io::Result<()> {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: name is a live, NUL-terminated path throughout the call.
        let result = unsafe {
            libc::fchmodat(
                libc::AT_FDCWD,
                name.as_ptr(),
                0o600,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    )))]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }
}

// SQLite can silently discard a malformed WAL during recovery. For a
// nonempty WAL that appeared since preflight, verify the header *before*
// handing it to SQLite. Never open an extra descriptor for the primary
// or SHM: those files carry the process-wide POSIX locks.
#[cfg(unix)]
fn verify_new_wal(file: &SqliteFile, expected: &fs::Metadata) -> io::Result<()> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut wal = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&file.path)
    {
        Ok(wal) => wal,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let meta = wal.metadata()?;
    validate_owner(&meta)?;
    if !meta.is_file() || identity(&meta) != identity(expected) {
        return Err(io::Error::other("SQLite WAL changed before inspection"));
    }
    SqliteFile::require_private(Some(&meta))?;
    // SQLite WAL format, walIndexRecover and walChecksumBytes. The low
    // magic bit selects the word order for the checksum of the first 24 bytes.
    let mut bytes = [0u8; 32];
    wal.read_exact(&mut bytes)?;
    let word = |i: usize| [bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]];
    let be = |i| u32::from_be_bytes(word(i));
    let magic = be(0);
    let page = be(8);
    let native = |i| {
        if magic & 1 == 0 {
            u32::from_le_bytes(word(i))
        } else {
            be(i)
        }
    };
    let (mut a, mut b) = (0u32, 0u32);
    for offset in [0, 8, 16] {
        a = a.wrapping_add(native(offset)).wrapping_add(b);
        b = b.wrapping_add(native(offset + 4)).wrapping_add(a);
    }
    if magic & !1 != 0x377f_0682
        || be(4) != 3_007_000
        || !(512..=65536).contains(&page)
        || !page.is_power_of_two()
        || (a, b) != (be(24), be(28))
    {
        return Err(io::Error::other("invalid new SQLite WAL header"));
    }
    Ok(())
}

// The last SQLite client may checkpoint and unlink both sidecars until
// our first read takes a shared lock. Keep the original primary throughout.
// Paths must live in a trusted directory. Metadata cannot authenticate a
// same-uid writer replacing private files before SQLite acquires its lock.
fn recognize(
    file: &Path,
    original: &[SqliteFile],
) -> Result<(Connection, Vec<SqliteFile>), LogError> {
    // No URI interpretation or permission to recreate a removed database.
    let conn = Connection::open_with_flags(
        file,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    original[0].verify()?;
    #[cfg(unix)]
    {
        // Last-close removes sidecars. It cannot install a different file.
        // Refuse a visible substitution *before* SQLite can resize or unlink
        // it. Another opener may create a private WAL pair where none
        // existed (or a still-empty file while assembling that pair).
        let current = check_files(file)?;
        let pair = current[1..].iter().all(|f| f.before.is_some());
        // The bundled SQLite uses a 32-byte WAL header and 32 KiB
        // wal-index regions. Reject impossible new files without opening
        // extra descriptors (closing one would release POSIX locks).
        const WAL_HEADER: u64 = 32;
        const SHM_REGION: u64 = 32 * 1024;
        for ((old, now), minimum) in original[1..]
            .iter()
            .zip(&current[1..])
            .zip([WAL_HEADER, SHM_REGION])
        {
            if !old.same_file(now)
                && let Some(meta) = &now.before
            {
                if old.before.is_some() || (meta.len() != 0 && (!pair || meta.len() < minimum)) {
                    return Err(
                        io::Error::other("unexpected SQLite sidecar before first read").into(),
                    );
                }
                SqliteFile::require_private(Some(meta))?;
                if minimum == WAL_HEADER && meta.len() != 0 {
                    verify_new_wal(now, meta)?;
                }
            }
        }
    }
    let version = read_version(&conn)?;
    let pinned = check_files(file)?;
    refuse_foreign(&conn, version)?;
    original[0].verify()?;
    #[cfg(unix)]
    if !original[0].same_file(&pinned[0]) {
        return Err(io::Error::other("SQLite file replaced during open").into());
    }
    for sidecar in &pinned[1..] {
        sidecar.verify()?;
    }
    #[cfg(unix)]
    if original[1..]
        .iter()
        .zip(&pinned[1..])
        .any(|(old, new)| !old.same_file(new))
    {
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        if mode != "wal" || pinned[1..].iter().any(|f| f.before.is_none()) {
            return Err(io::Error::other("unexpected SQLite sidecar change").into());
        }
    }
    Ok((conn, pinned))
}

fn open_reserved(file: &Path, original: &[SqliteFile]) -> Result<Connection, LogError> {
    let (conn, pinned) = recognize(file, original)?;
    #[cfg(unix)]
    let conn = {
        use std::os::unix::fs::MetadataExt;
        let primary = original[0].before.as_ref().expect("primary is required");
        // SQLite can regenerate either sidecar with the old primary's
        // permissions, including SHM during WAL-only recovery. Never chmod these newly observed files. Close
        // the recognition handle so SQLite can remove them, then
        // require private files on the operational connection.
        let (conn, pinned) = if primary.mode() & 0o077 != 0
            && original[1..].iter().zip(&pinned[1..]).any(|(old, new)| {
                !old.same_file(new)
                    && new
                        .before
                        .as_ref()
                        .is_some_and(|m| m.mode() & 0o777 == primary.mode() & 0o777)
            }) {
            original[0].tighten()?;
            drop(conn);
            original[0].verify()?;
            recognize(file, original)?
        } else {
            (conn, pinned)
        };
        for (old, new) in original[1..].iter().zip(&pinned[1..]) {
            if old.same_file(new) {
                new.tighten()?;
            } else {
                SqliteFile::require_private(new.verify()?.as_ref())?;
            }
        }
        conn
    };
    #[cfg(not(unix))]
    let _ = pinned;
    original[0].tighten()?;
    Ok(conn)
}

impl SqliteStore {
    /// Open (creating it when missing) the database at `path` and apply the
    /// embedded migrations. `":memory:"` gives a private in-memory database.
    ///
    /// A file at schema version 1 (written when senators were paths) is
    /// converted to flat names once, in one transaction, after a copy of it
    /// is written beside it (`<file>.pre-flat-names`, never removed). One
    /// that cannot be converted is refused, unchanged
    /// ([`LogError::Flatten`]).
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, LogError> {
        let path = path.as_ref();
        let file = (path.as_os_str() != ":memory:").then(|| path.to_path_buf());
        tokio::task::spawn_blocking(move || {
            let mut primary = None;
            let mut conn = if let Some(file) = &file {
                reserve(file)?;
                let mut files = check_files(file)?;
                let conn = open_reserved(file, &files)?;
                let mut db = files.remove(0);
                db.path = std::path::absolute(&db.path)?;
                primary = Some(db);
                conn
            } else {
                let conn = Connection::open_in_memory()?;
                conn.busy_timeout(Duration::from_secs(5))?;
                conn
            };
            // Journal mode answers with a row, so it is read, not executed.
            let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
            migrate(&mut conn, file.as_deref())?;
            Ok(Self {
                conn: Arc::new(Mutex::new(Some(conn))),
                access: Access::Raw(Arc::new(tokio::sync::Mutex::new(primary))),
            })
        })
        .await
        .map_err(task_failed)?
    }

    /// What the file at `path` is, reading only ([`crate::inspect`]).
    pub(crate) async fn inspect_path(path: &Path) -> Result<crate::Inspection, LogError> {
        match check_files(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(crate::Inspection::Missing),
            result => result?,
        };
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || -> Result<crate::Inspection, LogError> {
            let conn = Connection::open_with_flags(
                &path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            conn.busy_timeout(Duration::from_secs(5))?;
            let version = read_version(&conn)?;
            refuse_foreign(&conn, version)?;
            let epoch = conn
                .query_row("SELECT epoch FROM log_meta", [], |r| r.get::<_, String>(0))
                .optional()
                .ok()
                .flatten();
            Ok(crate::Inspection::Log {
                epoch,
                pending: usize::try_from(version).unwrap_or(0) < MIGRATIONS.len(),
            })
        })
        .await
        .map_err(task_failed)?
    }

    /// Run `f` on the blocking pool with the connection.
    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, LogError> + Send + 'static,
    ) -> Result<T, LogError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = store.conn.lock().unwrap_or_else(PoisonError::into_inner);
            // Pin ownership only inside the connection mutex. A cancelled
            // call may finish, but a queued call cannot inherit its pin.
            let _owner = match store.access {
                Access::Raw(_) => None,
                Access::Engine(owner) => Some(
                    owner
                        .upgrade()
                        .ok_or_else(|| LogError::Invalid("SQLite engine stopped".into()))?,
                ),
            };
            f(conn
                .as_mut()
                .ok_or_else(|| LogError::Invalid("SQLite store closed".into()))?)
        })
        .await
        .map_err(task_failed)?
    }
}

fn task_failed(error: tokio::task::JoinError) -> LogError {
    LogError::Task(error.to_string())
}

fn read_version(conn: &Connection) -> Result<i64, LogError> {
    match conn.query_row("PRAGMA user_version", [], |r| r.get(0)) {
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::NotADatabase =>
        {
            Err(foreign::foreign("it is not a SQLite database"))
        }
        result => Ok(result?),
    }
}

/// Refuse a file that is not a Senate log, reading only: a file that is not
/// a SQLite database at all, one with tables of someone else's, or one at a
/// schema Senate does not know.
fn refuse_foreign(conn: &Connection, version: i64) -> Result<(), LogError> {
    let inspected = (|| -> rusqlite::Result<(i64, Vec<String>, Option<Vec<String>>)> {
        let mut statement = conn.prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )?;
        let tables = statement
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let events = if tables.iter().any(|t| t == "events") {
            let mut statement = conn.prepare("SELECT name FROM pragma_table_info('events')")?;
            Some(
                statement
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            )
        } else {
            None
        };
        Ok((version, tables, events))
    })();
    let (version, tables, events) = match inspected {
        Ok(found) => found,
        // Not a database at all: the header is not SQLite's.
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::NotADatabase =>
        {
            return Err(foreign::foreign("it is not a SQLite database"));
        }
        Err(other) => return Err(other.into()),
    };
    match foreign::sqlite_refusal(version, &tables, events.as_deref(), MIGRATIONS.len()) {
        Some(detail) => Err(foreign::foreign(detail)),
        None => Ok(()),
    }
}

fn migrate(conn: &mut Connection, file: Option<&Path>) -> Result<(), LogError> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    for (n, step) in MIGRATIONS
        .iter()
        .enumerate()
        .skip(usize::try_from(version).unwrap_or(0))
    {
        let version = i64::try_from(n + 1).unwrap_or(i64::MAX);
        match step {
            Step::Sql(sql) => {
                let tx = conn.transaction()?;
                tx.execute_batch(sql)?;
                tx.pragma_update(None, "user_version", version)?;
                tx.commit()?;
            }
            Step::FlatNames => flatten_names(conn, file, version)?,
        }
    }
    // The epoch is minted once, when the log is created.
    conn.execute(
        "INSERT OR IGNORE INTO log_meta (singleton, epoch) VALUES (1, ?1)",
        [mint_epoch()],
    )?;
    Ok(())
}

/// Schema step 2: convert a log written when senators were paths to flat
/// names ([`crate::flatten`]), once. Everything is read and checked first;
/// a log that cannot be converted is refused with nothing changed. A log
/// with something to convert is copied beside the file before the one
/// transaction that rewrites it and records the version, so a crash leaves
/// either the original or the converted file, and the copy.
fn flatten_names(conn: &mut Connection, file: Option<&Path>, version: i64) -> Result<(), LogError> {
    use crate::flatten::{Flattener, Place};
    let mut scan = Flattener::new();
    let events: Vec<(String, i64, String)> = {
        let mut stmt = conn.prepare("SELECT committee, seq, envelope FROM events")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut parsed = Vec::with_capacity(events.len());
    for (committee, seq, envelope) in events {
        let value: serde_json::Value = serde_json::from_str(&envelope)
            .map_err(|e| LogError::Corrupt(format!("event envelope {committee} {seq}: {e}")))?;
        scan.see_envelope(
            &value,
            &Place::Event {
                committee: committee.clone(),
                seq,
            },
        );
        parsed.push((committee, seq, value));
    }
    let cursors: Vec<(String, String)> = {
        let mut stmt = conn.prepare("SELECT DISTINCT committee, owner FROM cursors")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (committee, owner) in &cursors {
        scan.see_address(
            owner,
            &Place::Cursor {
                committee: committee.clone(),
                owner: owner.clone(),
            },
        );
    }
    let beats: Vec<(String, String)> = {
        let mut stmt = conn.prepare("SELECT committee, agent FROM heartbeats")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (committee, agent) in &beats {
        scan.see_agent(
            agent,
            &Place::Heartbeat {
                committee: committee.clone(),
                agent: agent.clone(),
            },
        );
    }
    scan.check()?;
    if scan.has_paths()
        && let Some(file) = file
    {
        backup(conn, file)?;
    }
    let tx = conn.transaction()?;
    if scan.has_paths() {
        for (committee, seq, value) in &parsed {
            let converted = Flattener::envelope(value);
            if &converted == value {
                continue;
            }
            let from = converted
                .get("from")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            tx.execute(
                "UPDATE events SET from_addr = ?1, envelope = ?2 WHERE committee = ?3 AND seq = ?4",
                params![from, converted.to_string(), committee, seq],
            )?;
        }
        for (committee, owner) in &cursors {
            let flat = Flattener::address(owner);
            if &flat != owner {
                tx.execute(
                    "UPDATE cursors SET owner = ?1 WHERE committee = ?2 AND owner = ?3",
                    params![flat, committee, owner],
                )?;
            }
        }
        for (committee, agent) in &beats {
            let flat = Flattener::agent(agent);
            if &flat != agent {
                tx.execute(
                    "UPDATE heartbeats SET agent = ?1 WHERE committee = ?2 AND agent = ?3",
                    params![flat, committee, agent],
                )?;
            }
        }
        tracing::info!(
            agents = ?scan.owners(),
            "converted the log to flat senator names"
        );
    }
    tx.pragma_update(None, "user_version", version)?;
    tx.commit()?;
    Ok(())
}

/// Copy the database at `file` to `<file>.pre-flat-names` (a free numbered
/// name when that exists), consistently, before it is converted. The copy
/// is never removed.
fn backup(conn: &Connection, file: &Path) -> Result<std::path::PathBuf, LogError> {
    let base = format!("{}.{PRE_FLAT_NAMES}", file.display());
    let mut target = std::path::PathBuf::from(&base);
    let mut n = 1;
    while !reserve(&target)? {
        target = std::path::PathBuf::from(format!("{base}.{n}"));
        n += 1;
    }
    let to = target.to_string_lossy().into_owned();
    conn.execute("VACUUM INTO ?1", [&to])?;
    tracing::info!(copy = %target.display(), "saved the log before converting its names");
    Ok(target)
}

fn seq_to_db(seq: Seq) -> Result<i64, LogError> {
    i64::try_from(seq.0).map_err(|_| LogError::Invalid(format!("seq {seq} exceeds i64::MAX")))
}

fn seq_from_db(value: i64) -> Result<Seq, LogError> {
    u64::try_from(value)
        .map(Seq)
        .map_err(|_| LogError::Corrupt(format!("negative seq {value}")))
}

fn limit_to_db(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

fn decode_event(envelope: &str) -> Result<Event, LogError> {
    serde_json::from_str(envelope).map_err(|e| LogError::Corrupt(format!("event envelope: {e}")))
}

fn decode_committee(value: String) -> Result<CommitteeId, LogError> {
    CommitteeId::new(value).map_err(|e| LogError::Corrupt(e.to_string()))
}

fn time_to_db(at: DateTime<Utc>) -> String {
    at.trunc_subsecs(6)
        .to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn time_from_db(value: &str) -> Result<DateTime<Utc>, LogError> {
    DateTime::parse_from_rfc3339(value)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| LogError::Corrupt(format!("timestamp {value:?}: {e}")))
}

fn events(
    conn: &Connection,
    sql: &str,
    args: impl rusqlite::Params,
) -> Result<Vec<Event>, LogError> {
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map(args, |r| r.get::<_, String>(0))?;
    rows.map(|envelope| decode_event(&envelope?)).collect()
}

fn stored_by_id(conn: &Connection, committee: &str, id: &str) -> Result<Option<Event>, LogError> {
    let envelope: Option<String> = conn
        .query_row(
            "SELECT envelope FROM events WHERE committee = ?1 AND id = ?2",
            [committee, id],
            |r| r.get(0),
        )
        .optional()?;
    envelope.as_deref().map(decode_event).transpose()
}

fn decode_mirror(row: &Row<'_>) -> Result<MirrorRef, LogError> {
    Ok(MirrorRef {
        committee: decode_committee(row.get("committee")?)?,
        seq: seq_from_db(row.get("seq")?)?,
        platform: row.get("platform")?,
        target: row.get("target")?,
        message_ref: row.get("message_ref")?,
        thread_ref: row.get("thread_ref")?,
    })
}

#[async_trait]
impl LogStore for SqliteStore {
    async fn acquire_engine(&self) -> Result<Option<EngineLease>, LogError> {
        let Access::Raw(slot) = &self.access else {
            return Err(engine_busy());
        };
        let slot = slot.clone().try_lock_owned().map_err(|_| engine_busy())?;
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let file = slot.as_ref().map(SqliteFile::lock_engine).transpose()?;
            let (release, released) = oneshot::channel();
            let owner = Arc::new(EngineLock {
                _file: file,
                _slot: slot,
                _released: release,
            });
            Ok(Some(EngineLease {
                store: Arc::new(SqliteStore {
                    conn,
                    access: Access::Engine(Arc::downgrade(&owner)),
                }),
                owner,
                released,
            }))
        })
        .await
        .map_err(task_failed)?
    }

    async fn close(&self) -> Result<(), LogError> {
        if matches!(self.access, Access::Engine(_)) {
            return Err(LogError::Invalid(
                "only the original SQLite store can close its connection".into(),
            ));
        }
        // Aborting a caller cannot stop its spawn_blocking job. Serialize
        // the final SQLite close with those jobs, even when actors retain
        // handles. A queued job that acquires the mutex later sees None.
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(db) = guard.take()
                && let Err((db, error)) = db.close()
            {
                *guard = Some(db);
                return Err(LogError::from(error));
            }
            Ok(())
        })
        .await
        .map_err(task_failed)?
    }

    async fn append(&self, event: NewEvent) -> Result<Appended, LogError> {
        check_storable(&event)?;
        self.run(move |conn| {
            let committee = event.committee.as_str().to_string();
            let id = event.id.to_string();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(stored) = stored_by_id(&tx, &committee, &id)? {
                return Ok(Appended {
                    event: stored,
                    duplicate: true,
                });
            }
            if let Some(receipt) = crate::store::WebhookReceipt::of(&event) {
                let envelope: Option<String> = tx.query_row(
                    "SELECT envelope FROM events
                     WHERE committee = ?1 AND from_addr GLOB 'trigger::*'
                       AND from_addr = ?2 AND ts >= ?3
                       AND json_extract(envelope, '$.meta.trigger.payload_sha256') IS NOT NULL
                       AND (json_extract(envelope, '$.meta.trigger.delivery_id') = ?4
                         OR json_extract(envelope, '$.meta.trigger.payload_sha256') = ?5)
                     ORDER BY seq LIMIT 1",
                    params![committee, event.from.to_string(), time_to_db(receipt.since),
                            receipt.delivery, receipt.digest],
                    |row| row.get(0),
                ).optional()?;
                if let Some(envelope) = envelope {
                    return Ok(Appended { event: decode_event(&envelope)?, duplicate: true });
                }
            }
            let last: Option<i64> = tx
                .query_row(
                    "SELECT last_seq FROM committee_heads WHERE committee = ?1",
                    [&committee],
                    |r| r.get(0),
                )
                .optional()?;
            let seq = last.unwrap_or(0) + 1;
            tx.execute(
                "INSERT INTO committee_heads (committee, last_seq) VALUES (?1, ?2) \
                 ON CONFLICT (committee) DO UPDATE SET last_seq = excluded.last_seq",
                params![committee, seq],
            )?;
            let stored = event.into_event(seq_from_db(seq)?, now());
            let envelope = serde_json::to_string(&stored)
                .map_err(|e| LogError::Invalid(format!("event does not serialize: {e}")))?;
            let thread = stored.thread.map(seq_to_db).transpose()?;
            tx.execute(
                "INSERT INTO events (committee, seq, id, ts, kind, from_addr, thread, body, envelope) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    committee,
                    seq,
                    id,
                    time_to_db(stored.ts),
                    stored.kind.as_str(),
                    stored.from.to_string(),
                    thread,
                    stored.body,
                    envelope,
                ],
            )?;
            tx.commit()?;
            Ok(Appended {
                event: stored,
                duplicate: false,
            })
        })
        .await
    }

    async fn read(
        &self,
        committee: &CommitteeId,
        after: Seq,
        limit: usize,
    ) -> Result<Vec<Event>, LogError> {
        let committee = committee.as_str().to_string();
        self.run(move |conn| {
            // Past i64::MAX nothing is stored.
            let Ok(after) = seq_to_db(after) else {
                return Ok(Vec::new());
            };
            events(
                conn,
                "SELECT envelope FROM events WHERE committee = ?1 AND seq > ?2 \
                 ORDER BY seq LIMIT ?3",
                params![committee, after, limit_to_db(limit)],
            )
        })
        .await
    }

    async fn get(&self, committee: &CommitteeId, seq: Seq) -> Result<Option<Event>, LogError> {
        let committee = committee.as_str().to_string();
        self.run(move |conn| {
            let Ok(seq) = seq_to_db(seq) else {
                return Ok(None);
            };
            Ok(events(
                conn,
                "SELECT envelope FROM events WHERE committee = ?1 AND seq = ?2",
                params![committee, seq],
            )?
            .pop())
        })
        .await
    }

    async fn get_by_id(
        &self,
        committee: &CommitteeId,
        id: &EventId,
    ) -> Result<Option<Event>, LogError> {
        let committee = committee.to_string();
        let id = id.to_string();
        self.run(move |conn| stored_by_id(conn, &committee, &id))
            .await
    }

    async fn head(&self, committee: &CommitteeId) -> Result<Seq, LogError> {
        let committee = committee.as_str().to_string();
        self.run(move |conn| {
            let last: Option<i64> = conn
                .query_row(
                    "SELECT last_seq FROM committee_heads WHERE committee = ?1",
                    [committee],
                    |r| r.get(0),
                )
                .optional()?;
            last.map_or(Ok(Seq::ZERO), seq_from_db)
        })
        .await
    }

    async fn committees(&self) -> Result<Vec<CommitteeId>, LogError> {
        self.run(|conn| {
            // BINARY collation is SQLite's default: byte order, as promised.
            let mut stmt =
                conn.prepare("SELECT committee FROM committee_heads ORDER BY committee")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.map(|name| decode_committee(name?)).collect()
        })
        .await
    }

    async fn cursor(
        &self,
        committee: &CommitteeId,
        owner: &CursorOwner,
        name: &str,
    ) -> Result<Option<Seq>, LogError> {
        let (committee, owner, name) = (
            committee.as_str().to_string(),
            owner.key(),
            name.to_string(),
        );
        self.run(move |conn| {
            let seq: Option<i64> = conn
                .query_row(
                    "SELECT seq FROM cursors WHERE committee = ?1 AND owner = ?2 AND name = ?3",
                    [committee, owner, name],
                    |r| r.get(0),
                )
                .optional()?;
            seq.map(seq_from_db).transpose()
        })
        .await
    }

    async fn set_cursor(
        &self,
        committee: &CommitteeId,
        owner: &CursorOwner,
        name: &str,
        seq: Seq,
    ) -> Result<(), LogError> {
        let (committee, owner, name) = (
            committee.as_str().to_string(),
            owner.key(),
            name.to_string(),
        );
        let seq = seq_to_db(seq)?;
        self.run(move |conn| {
            conn.execute(
                "INSERT INTO cursors (committee, owner, name, seq) VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT (committee, owner, name) DO UPDATE SET seq = excluded.seq",
                params![committee, owner, name, seq],
            )?;
            Ok(())
        })
        .await
    }

    async fn epoch(&self) -> Result<String, LogError> {
        self.run(|conn| Ok(conn.query_row("SELECT epoch FROM log_meta", [], |r| r.get(0))?))
            .await
    }

    async fn thread(&self, committee: &CommitteeId, root: Seq) -> Result<Vec<Event>, LogError> {
        let committee = committee.as_str().to_string();
        self.run(move |conn| {
            let Ok(root) = seq_to_db(root) else {
                return Ok(Vec::new());
            };
            events(
                conn,
                "SELECT envelope FROM events \
                 WHERE committee = ?1 AND (seq = ?2 OR (thread = ?2 AND seq > ?2)) ORDER BY seq",
                params![committee, root],
            )
        })
        .await
    }

    async fn bindings(&self) -> Result<Vec<Event>, LogError> {
        self.run(|conn| {
            events(
                conn,
                "SELECT envelope FROM events WHERE kind = 'binding' ORDER BY committee, seq",
                [],
            )
        })
        .await
    }

    async fn search(
        &self,
        committee: &CommitteeId,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Event>, LogError> {
        let terms = search_terms(query);
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let committee = committee.as_str().to_string();
        self.run(move |conn| {
            // Newest first; only a hit's envelope is decoded.
            let mut stmt = conn.prepare_cached(
                "SELECT body, envelope FROM events WHERE committee = ?1 ORDER BY seq DESC",
            )?;
            let mut rows = stmt.query([committee])?;
            let mut hits = Vec::new();
            while let Some(row) = rows.next()? {
                if matches_terms(&row.get::<_, String>(0)?, &terms) {
                    hits.push(decode_event(&row.get::<_, String>(1)?)?);
                    if hits.len() == limit {
                        break;
                    }
                }
            }
            Ok(hits)
        })
        .await
    }

    async fn put_mirror(&self, mirror: MirrorRef) -> Result<(), LogError> {
        let seq = seq_to_db(mirror.seq)?;
        self.run(move |conn| {
            conn.execute(
                "INSERT OR IGNORE INTO mirrors (committee, seq, platform, target, message_ref, thread_ref) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    mirror.committee.as_str(),
                    seq,
                    mirror.platform,
                    mirror.target,
                    mirror.message_ref,
                    mirror.thread_ref,
                ],
            )?;
            Ok(())
        })
        .await
    }

    async fn mirrors_of_seq(
        &self,
        committee: &CommitteeId,
        seq: Seq,
        platform: &str,
    ) -> Result<Vec<MirrorRef>, LogError> {
        let (committee, platform) = (committee.as_str().to_string(), platform.to_string());
        self.run(move |conn| {
            let Ok(seq) = seq_to_db(seq) else {
                return Ok(Vec::new());
            };
            let mut stmt = conn.prepare_cached(
                "SELECT committee, seq, platform, target, message_ref, thread_ref FROM mirrors \
                 WHERE committee = ?1 AND seq = ?2 AND platform = ?3 ORDER BY target",
            )?;
            let mut rows = stmt.query(params![committee, seq, platform])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(decode_mirror(row)?);
            }
            Ok(out)
        })
        .await
    }

    async fn mirror_of_message(
        &self,
        platform: &str,
        message_ref: &str,
    ) -> Result<Option<MirrorRef>, LogError> {
        let (platform, message_ref) = (platform.to_string(), message_ref.to_string());
        self.run(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT committee, seq, platform, target, message_ref, thread_ref FROM mirrors \
                 WHERE platform = ?1 AND message_ref = ?2 \
                 ORDER BY committee, seq, target LIMIT 1",
            )?;
            let mut rows = stmt.query(params![platform, message_ref])?;
            rows.next()?.map(decode_mirror).transpose()
        })
        .await
    }

    async fn record_heartbeat(
        &self,
        committee: &CommitteeId,
        heartbeat: Heartbeat,
        at: DateTime<Utc>,
    ) -> Result<(), LogError> {
        let committee = committee.as_str().to_string();
        let cursor = seq_to_db(heartbeat.cursor)?;
        self.run(move |conn| {
            conn.execute(
                "INSERT INTO heartbeats (committee, agent, sessions, delivered_seq, seen_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (committee, agent) DO UPDATE SET \
                 sessions = excluded.sessions, delivered_seq = excluded.delivered_seq, \
                 seen_at = excluded.seen_at",
                params![
                    committee,
                    heartbeat.agent.to_string(),
                    i64::from(heartbeat.sessions),
                    cursor,
                    time_to_db(at),
                ],
            )?;
            Ok(())
        })
        .await
    }

    async fn heartbeats(&self, committee: &CommitteeId) -> Result<Vec<HeartbeatRecord>, LogError> {
        let committee = committee.clone();
        self.run(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT agent, sessions, delivered_seq, seen_at FROM heartbeats \
                 WHERE committee = ?1 ORDER BY agent",
            )?;
            let mut rows = stmt.query([committee.as_str()])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                let agent: SenatorName = row
                    .get::<_, String>(0)?
                    .parse()
                    .map_err(|e| LogError::Corrupt(format!("heartbeat agent: {e}")))?;
                let sessions: i64 = row.get(1)?;
                out.push(HeartbeatRecord {
                    committee: committee.clone(),
                    heartbeat: Heartbeat {
                        dir: None,
                        branch: None,
                        hosted: None,
                        paused: false,
                        agent: agent.clone(),
                        sessions: u32::try_from(sessions)
                            .map_err(|_| LogError::Corrupt(format!("sessions {sessions}")))?,
                        cursor: seq_from_db(row.get(2)?)?,
                        left: false,
                    },
                    agent,
                    at: time_from_db(&row.get::<_, String>(3)?)?,
                });
            }
            Ok(out)
        })
        .await
    }

    async fn last_heartbeat(
        &self,
        committee: &CommitteeId,
        agent: &SenatorName,
    ) -> Result<Option<HeartbeatRecord>, LogError> {
        let committee = committee.clone();
        let agent = agent.clone();
        self.run(move |conn| {
            let row: Option<(i64, i64, String)> = conn
                .query_row(
                    "SELECT sessions, delivered_seq, seen_at FROM heartbeats \
                     WHERE committee = ?1 AND agent = ?2",
                    params![committee.as_str(), agent.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((sessions, delivered, seen_at)) = row else {
                return Ok(None);
            };
            Ok(Some(HeartbeatRecord {
                committee,
                heartbeat: Heartbeat {
                    dir: None,
                    branch: None,
                    hosted: None,
                    paused: false,
                    agent: agent.clone(),
                    sessions: u32::try_from(sessions)
                        .map_err(|_| LogError::Corrupt(format!("sessions {sessions}")))?,
                    cursor: seq_from_db(delivered)?,
                    left: false,
                },
                agent,
                at: time_from_db(&seen_at)?,
            }))
        })
        .await
    }

    async fn registry(&self, prefix: &str) -> Result<Vec<(String, serde_json::Value)>, LogError> {
        let prefix = prefix.to_string();
        self.run(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT key, value FROM registry WHERE substr(key, 1, ?2) = ?1 ORDER BY key",
            )?;
            let len = i64::try_from(prefix.len()).unwrap_or(i64::MAX);
            let rows = stmt.query_map(params![prefix, len], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (key, text) = row?;
                let value = serde_json::from_str(&text)
                    .map_err(|e| LogError::Corrupt(format!("registry {key}: {e}")))?;
                out.push((key, value));
            }
            Ok(out)
        })
        .await
    }

    async fn registry_value(&self, key: &str) -> Result<Option<serde_json::Value>, LogError> {
        let key = key.to_owned();
        self.run(move |conn| {
            let value: Option<String> = conn
                .query_row("SELECT value FROM registry WHERE key = ?1", [&key], |r| {
                    r.get(0)
                })
                .optional()?;
            value
                .map(|v| {
                    serde_json::from_str(&v)
                        .map_err(|e| LogError::Corrupt(format!("registry {key}: {e}")))
                })
                .transpose()
        })
        .await
    }

    async fn insert_registry(&self, key: &str, value: serde_json::Value) -> Result<bool, LogError> {
        let key = key.to_owned();
        self.run(move |conn| {
            let inserted = conn.execute(
                "INSERT INTO registry (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO NOTHING",
                params![key, value.to_string()],
            )?;
            Ok(inserted == 1)
        })
        .await
    }

    async fn put_registry(
        &self,
        key: &str,
        value: Option<serde_json::Value>,
    ) -> Result<(), LogError> {
        let key = key.to_string();
        self.run(move |conn| {
            match value {
                Some(value) => conn.execute(
                    "INSERT INTO registry (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![key, value.to_string()],
                )?,
                None => conn.execute("DELETE FROM registry WHERE key = ?1", [key])?,
            };
            Ok(())
        })
        .await
    }
}

#[cfg(all(test, unix))]
mod file_tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[tokio::test]
    async fn engine_handoff_drains_cancelled_work_but_rejects_queued_work() -> Result<(), LogError>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log");
        let raw = SqliteStore::open(&path).await?;
        let peer = SqliteStore::open(&path).await?;
        let lease = raw.acquire_engine().await?.unwrap();
        let scoped = lease.store.clone();
        let worker = scoped.clone();
        let (entered, running) = oneshot::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            worker
                .run(move |conn| {
                    entered.send(()).unwrap();
                    paused.recv().unwrap();
                    conn.execute_batch("SELECT 1")?;
                    Ok(())
                })
                .await
        });
        running.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let mut queued = std::pin::pin!(scoped.put_registry("stale", Some(true.into())));
        let mut releasing = std::pin::pin!(lease.release());
        tokio::select! {
            biased;
            result = &mut queued => panic!("ran while the connection was busy: {result:?}"),
            () = &mut releasing => panic!("released the file while SQLite work was active"),
            () = std::future::ready(()) => {}
        }
        assert!(matches!(
            peer.acquire_engine().await,
            Err(LogError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock
        ));
        resume.send(()).unwrap();
        releasing.await;
        let _next = peer.acquire_engine().await?.unwrap();
        assert!(queued.await.is_err());
        assert!(scoped.close().await.is_err());
        assert_eq!(raw.registry_value("stale").await?, None);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_drains_cancelled_work_and_retires_retained_handles() -> Result<(), LogError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log");
        let store = Arc::new(SqliteStore::open(&path).await?);
        let epoch = store.epoch().await?;
        let retained = store.clone();
        let worker = store.clone();
        let (entered, running) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            worker
                .run(move |conn| {
                    entered.send(()).unwrap();
                    resume.recv().unwrap();
                    conn.execute_batch("SELECT 1")?;
                    Ok(())
                })
                .await
        });
        running.recv().unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        // The cancelled caller is gone but its blocking work still owns
        // the mutex. Start closing before letting that operation finish.
        let mut closing = std::pin::pin!(store.close());
        tokio::select! {
            biased;
            result = &mut closing => panic!("closed while SQLite work was active: {result:?}"),
            () = std::future::ready(()) => {}
        }
        release.send(()).unwrap();
        closing.await?;
        assert!(retained.epoch().await.is_err());
        retained.close().await?;
        assert!(!dir.path().join("log-wal").exists());
        assert!(!dir.path().join("log-shm").exists());
        let reopened = SqliteStore::open(&path).await?;
        assert_eq!(reopened.epoch().await?, epoch);
        Ok(())
    }

    #[tokio::test]
    async fn rejects_redirected_database_and_sidecars() -> Result<(), LogError> {
        for name in ["log", "log-wal", "log-shm"] {
            let dir = tempfile::tempdir()?;
            let target = dir.path().join("outside");
            fs::write(&target, b"untouched")?;
            let path = dir.path().join("log");
            if name != "log" {
                reserve(&path)?;
            }
            symlink(&target, dir.path().join(name))?;
            assert!(matches!(
                SqliteStore::open(&path).await,
                Err(LogError::Io(_))
            ));
            assert!(matches!(
                SqliteStore::inspect_path(&path).await,
                Err(LogError::Io(_))
            ));
            assert_eq!(fs::read(&target)?, b"untouched");
        }
        Ok(())
    }

    #[test]
    fn a_replaced_inode_is_rejected_before_chmod() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log");
        reserve(&path)?;
        let files = check_files(&path)?;
        fs::rename(&path, dir.path().join("original"))?;
        reserve(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(files.iter().try_for_each(SqliteFile::tighten).is_err());
        assert_eq!(fs::metadata(path)?.permissions().mode() & 0o777, 0o644);
        Ok(())
    }

    #[tokio::test]
    async fn recovery_preserves_commits_and_cursors_while_another_writer_is_busy()
    -> Result<(), LogError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log");
        let store = SqliteStore::open(&path).await?;
        let epoch = store.epoch().await?;
        let committee = CommitteeId::new("demo").unwrap();
        let actor: SenatorName = "demo".parse().unwrap();
        let owner = CursorOwner::from(actor.clone());
        let reader = Connection::open(&path)?;
        reader.execute_batch("BEGIN; SELECT * FROM events")?;
        let event = store
            .append(NewEvent::new(
                committee.clone(),
                senate_core::Kind::Note,
                senate_core::Address::Senator(actor),
                "committed",
            ))
            .await?
            .event;
        store
            .set_cursor(&committee, &owner, "seen", event.seq)
            .await?;
        let writer = Connection::open(&path)?;
        writer.execute_batch("BEGIN IMMEDIATE; DELETE FROM events")?;

        // The writer is parked. Capture the committed database and WAL
        // without a checkpoint or an SHM file, as after an interrupted run.
        let recovered = dir.path().join("recovered");
        fs::copy(&path, &recovered)?;
        fs::copy(dir.path().join("log-wal"), dir.path().join("recovered-wal"))?;
        for file in [&recovered, &dir.path().join("recovered-wal")] {
            fs::set_permissions(file, fs::Permissions::from_mode(0o644))?;
        }
        let mut busy = open_reserved(&path, &check_files(&path)?)?;
        busy.busy_timeout(Duration::ZERO)?;
        assert!(matches!(migrate(&mut busy, Some(&path)),
            Err(LogError::Sqlite(rusqlite::Error::SqliteFailure(e, _)))
                if e.code == rusqlite::ErrorCode::DatabaseBusy));
        drop(busy);
        writer.execute_batch("ROLLBACK")?;
        reader.execute_batch("COMMIT")?;
        drop((reader, writer));
        store.close().await?;

        for db in [path, recovered] {
            let reopened = SqliteStore::open(&db).await?;
            assert_eq!(reopened.epoch().await?, epoch);
            assert_eq!(
                reopened.get(&committee, event.seq).await?.as_ref(),
                Some(&event)
            );
            assert_eq!(
                reopened.cursor(&committee, &owner, "seen").await?,
                Some(event.seq)
            );
            reopened.close().await?;
            assert_eq!(fs::metadata(db)?.permissions().mode() & 0o777, 0o600);
        }
        Ok(())
    }

    #[tokio::test]
    async fn last_close_between_snapshot_and_read_recreates_private_wal() -> Result<(), LogError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log");
        let first = SqliteStore::open(&path).await?;
        assert!(!reserve(&path)?);
        let original = check_files(&path)?;
        assert!(original[1..].iter().all(|f| f.before.is_some()));
        drop(first);
        assert!(check_files(&path)?[1..].iter().all(|f| f.before.is_none()));

        let second = open_reserved(&path, &original)?;
        second.execute_batch("SELECT * FROM log_meta")?;
        original[0].verify()?;
        for sidecar in &check_files(&path)?[1..] {
            // Filesystems may reuse an inode immediately after unlink.
            assert_eq!(
                sidecar.before.as_ref().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn legacy_last_close_preserves_epoch_and_private_sidecars() -> Result<(), LogError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log");
        let first = SqliteStore::open(&path).await?;
        let epoch = first.epoch().await?;
        for file in check_files(&path)? {
            fs::set_permissions(file.path, fs::Permissions::from_mode(0o644))?;
        }
        let original = check_files(&path)?;
        first.close().await?;
        let second = open_reserved(&path, &original)?;
        assert_eq!(
            second.query_row("SELECT epoch FROM log_meta", [], |row| row
                .get::<_, String>(0))?,
            epoch
        );
        for file in check_files(&path)? {
            assert_eq!(file.before.unwrap().permissions().mode() & 0o777, 0o600);
        }
        Ok(())
    }

    #[test]
    fn reserved_database_is_never_recreated_or_redirected() -> Result<(), LogError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log");
        reserve(&path)?;
        let original = check_files(&path)?;
        fs::rename(&path, dir.path().join("moved"))?;
        assert!(open_reserved(&path, &original).is_err());
        assert!(!path.try_exists()?);
        reserve(&path)?;
        assert!(matches!(
            open_reserved(&path, &original),
            Err(LogError::Io(_))
        ));
        Ok(())
    }

    #[test]
    fn refuses_hard_links_before_sqlite_opens_files() -> io::Result<()> {
        for name in ["log", "log-wal", "log-shm"] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("log");
            if name != "log" {
                reserve(&path)?;
            }
            let target = dir.path().join("outside");
            fs::write(&target, b"outside")?;
            fs::hard_link(&target, dir.path().join(name))?;
            assert!(check_files(&path).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn never_repairs_new_or_substituted_sidecars() -> Result<(), LogError> {
        for name in ["log-wal", "log-shm"] {
            for (existed, mode) in [(false, 0o600), (true, 0o600), (false, 0o644), (true, 0o644)] {
                let dir = tempfile::tempdir()?;
                let path = dir.path().join("log");
                drop(SqliteStore::open(&path).await?);
                let sidecar = dir.path().join(name);
                if existed {
                    reserve(&sidecar)?;
                }
                let original = check_files(&path)?;
                if existed {
                    fs::rename(&sidecar, dir.path().join("old"))?;
                }
                fs::write(&sidecar, b"unrelated")?;
                fs::set_permissions(&sidecar, fs::Permissions::from_mode(mode))?;
                assert!(matches!(
                    open_reserved(&path, &original),
                    Err(LogError::Io(_))
                ));
                assert_eq!(fs::read(&sidecar)?, b"unrelated");
                assert_eq!(fs::metadata(&sidecar)?.permissions().mode() & 0o777, mode);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn distinguish_new_peer_sidecars_from_invalid_private_files() -> Result<(), LogError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log");
        SqliteStore::open(&path).await?.close().await?;
        let original = check_files(&path)?;
        let peer = SqliteStore::open(&path).await?;
        peer.put_registry("peer", Some(serde_json::json!(1)))
            .await?;
        let concurrent = open_reserved(&path, &original)?;
        peer.close().await?;
        drop(concurrent);
        for (wal, shm) in [(9, 9), (9, 32768), (32, 9), (32, 32768)] {
            let original = check_files(&path)?;
            let files = [
                (dir.path().join("log-wal"), wal),
                (dir.path().join("log-shm"), shm),
            ];
            for (file, size) in &files {
                assert!(reserve(file)?);
                fs::write(file, vec![b'x'; *size])?;
            }
            assert!(matches!(
                open_reserved(&path, &original),
                Err(LogError::Io(_))
            ));
            for (file, size) in files {
                assert_eq!(fs::read(&file)?, vec![b'x'; size]);
                assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o600);
                fs::remove_file(file)?;
            }
        }
        Ok(())
    }

    #[test]
    fn private_pair_needs_an_actual_wal() -> Result<(), LogError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log");
        reserve(&path)?;
        let original = check_files(&path)?;
        for name in ["log-wal", "log-shm"] {
            reserve(&dir.path().join(name))?;
        }
        assert!(matches!(
            open_reserved(&path, &original),
            Err(LogError::Io(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn pinned_sidecars_must_keep_their_identity() -> Result<(), LogError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log");
        let first = SqliteStore::open(&path).await?;
        let original = check_files(&path)?;
        let (second, pinned) = recognize(&path, &original)?;
        drop(first);
        for file in &pinned[1..] {
            let saved = file.path.with_extension("saved");
            fs::rename(&file.path, &saved)?;
            fs::write(&file.path, b"unrelated")?;
            fs::set_permissions(&file.path, fs::Permissions::from_mode(0o644))?;
            assert!(file.tighten().is_err());
            assert_eq!(
                fs::metadata(&file.path)?.permissions().mode() & 0o777,
                0o644
            );
            fs::rename(saved, &file.path)?;
        }
        drop(second);
        Ok(())
    }

    // F_GETLK omits the caller's own locks. Probe in a process that
    // owns no SQLite handles, without taking or releasing any locks.
    #[test]
    #[allow(unsafe_code)]
    fn reader_lock_probe() -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let Some(dir) = std::env::var_os("SENATE_TEST_READER_LOCKS") else {
            return Ok(());
        };
        for name in ["log", "log-shm"] {
            let file = fs::File::open(Path::new(&dir).join(name))?;
            // SAFETY: zero is valid for flock's integer fields. Start and
            // length zero query the entire inode, including bytes past EOF.
            let mut lock: libc::flock = unsafe { std::mem::zeroed() };
            lock.l_type = libc::F_WRLCK as _;
            lock.l_whence = libc::SEEK_SET as _;
            // SAFETY: the descriptor is live and F_GETLK writes one flock.
            if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock) } == -1 {
                return Err(io::Error::last_os_error());
            }
            let reader: libc::c_short = libc::F_RDLCK as _;
            assert_eq!(lock.l_type, reader, "{name}");
            // SAFETY: getppid has no preconditions.
            assert_eq!(lock.l_pid, unsafe { libc::getppid() }, "{name}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn tightening_a_legacy_wal_keeps_the_process_reader_locks() -> Result<(), LogError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log");
        let store = SqliteStore::open(&path).await?;
        store
            .run(|conn| {
                conn.execute_batch("BEGIN; SELECT * FROM log_meta;")?;
                Ok(())
            })
            .await?;
        let probe = || -> io::Result<()> {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "sqlite::file_tests::reader_lock_probe"])
                .env("SENATE_TEST_READER_LOCKS", dir.path())
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}"
            );
            Ok(())
        };
        for name in ["log", "log-wal", "log-shm"] {
            fs::set_permissions(dir.path().join(name), fs::Permissions::from_mode(0o644))?;
        }
        probe()?;
        let second = SqliteStore::open(&path).await?;
        for name in ["log", "log-wal", "log-shm"] {
            assert_eq!(
                fs::metadata(dir.path().join(name))?.permissions().mode() & 0o777,
                0o600
            );
        }
        probe()?;
        let lease = store.acquire_engine().await?.unwrap();
        assert!(matches!(
            second.acquire_engine().await,
            Err(LogError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock
        ));
        lease.release().await;
        probe()?;
        Ok(())
    }

    #[tokio::test]
    async fn refuses_redirected_or_replaced_engine_files() -> Result<(), LogError> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("log");
        let store = SqliteStore::open(&db).await?;
        let lock = dir.path().join("log.senate-engine.lock");
        assert!(!lock.exists());
        symlink(&db, &lock)?;
        assert!(store.acquire_engine().await.is_err());
        fs::remove_file(&lock)?;
        fs::hard_link(&db, &lock)?;
        assert!(store.acquire_engine().await.is_err());
        fs::remove_file(&lock)?;
        let lease = store.acquire_engine().await?.unwrap();
        lease.release().await;
        assert_eq!(fs::metadata(&lock)?.permissions().mode() & 0o777, 0o600);
        fs::rename(&db, dir.path().join("saved"))?;
        fs::write(&db, b"other")?;
        assert!(store.acquire_engine().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn tightens_only_recognized_logs_and_their_sidecars() -> Result<(), LogError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log");
        let mode = |p: &Path| fs::metadata(p).map(|m| m.permissions().mode() & 0o777);
        let legacy = |p: &Path| fs::set_permissions(p, fs::Permissions::from_mode(0o644));
        let other = dir.path().join("foreign");
        Connection::open(&other)?.execute_batch("CREATE TABLE other (id INTEGER)")?;
        legacy(&other)?;
        assert!(matches!(
            SqliteStore::open(&other).await,
            Err(LogError::ForeignDatabase(_))
        ));
        assert_eq!(mode(&other)?, 0o644);

        drop(SqliteStore::open(&path).await?);
        legacy(&path)?;
        let _store = SqliteStore::open(&path).await?;
        let files = [
            &path,
            &dir.path().join("log-wal"),
            &dir.path().join("log-shm"),
        ];
        for file in files {
            assert_eq!(mode(file)?, 0o600);
            legacy(file)?;
        }
        let _second = SqliteStore::open(&path).await?;
        for file in files {
            assert_eq!(mode(file)?, 0o600);
        }
        Ok(())
    }
}
