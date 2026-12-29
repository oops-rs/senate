//! One encrypted cursor + aggregate per session, with a separate staging
//! slot during rebuilds. Live ACP occupancy has independent scope and lifetime.
use agentamer::transcript::{Cursor, Error, Limits};
use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::path::Path;

use super::cursor::{Vault, random};
use super::observation::{
    ContextObservationState, ContextUnavailableReason as Reason, READER_STATE_VERSION, poll_bounded,
};
use super::reconcile::{
    AcpOccupancyRecord, ReconcileInput, SessionContextReport, SessionSeatMetadata, reconcile_report,
};
use super::source::{
    ResolvedSessionSource, SessionIdentityBinding, TranscriptSourceIdentity,
    resolve_authorized_source, resolve_identity,
};
use crate::{
    config::ContextConfig,
    session::{Runtime, Session},
    timeline::Index,
};

pub const ON_DEMAND_MAX_BATCHES: usize = 4;
const BACKGROUND_MAX_BATCHES: usize = 1;
/// A background slice reads on until it has read this much, then writes once.
/// A write replaces the whole record, some 250 KB, and a transcript that is
/// read again from the start has hundreds of batches. As much as one batch of
/// the default [`Limits`] may read, so a slice stays below twice that.
const BACKGROUND_SLICE_BYTES: u64 = 16 << 20;

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS context_observations (
        session_id TEXT PRIMARY KEY,
        committed BLOB,
        staging BLOB,
        fingerprints INTEGER NOT NULL DEFAULT 0,
        acp BLOB
    );
    CREATE INDEX IF NOT EXISTS context_keyed ON context_observations(fingerprints) WHERE fingerprints<>0;
";

/// The released history index has no context tables. Recognize only the
/// early development layouts here. Their disposable cursor and key columns
/// were stored in cleartext, so rebuild them from the authorized source.
pub(crate) fn initialize(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if tx.table_exists(None, "context_keys")?
        && tx
            .prepare("SELECT * FROM context_keys LIMIT 0")?
            .column_names()
            == ["session_id", "hmac_key", "created_at"]
    {
        tx.execute_batch("DROP TABLE context_keys")?;
    }
    let required = ["session_id", "committed", "staging", "fingerprints", "acp"];
    if tx.table_exists(None, "context_observations")? {
        let (complete, draft) = {
            let stmt = tx.prepare("SELECT * FROM context_observations LIMIT 0")?;
            let fields = stmt.column_names();
            let complete = required.iter().all(|field| fields.contains(field));
            let draft = (fields.contains(&"session_id")
                && fields.iter().all(|name| required.contains(name)))
                || fields
                    == [
                        "session_id",
                        "native_session_id",
                        "runtime",
                        "incarnation",
                        "reader_version",
                        "source_stamp",
                        "cursor",
                        "snapshot",
                        "boundaries",
                        "window_ring",
                        "tool_summary",
                        "diagnostics",
                        "acp_occupancy",
                        "updated_at",
                        "last_discontinuity_at",
                        "discontinuities",
                    ];
            (complete, draft)
        };
        // TEXT PRIMARY KEY also has a unique index. Composite and partial
        // indexes cannot satisfy the writers' ON CONFLICT(session_id).
        let keyed: bool = tx.query_row(
            "SELECT EXISTS (
                SELECT 1 FROM pragma_index_list('context_observations') AS i
                WHERE i.[unique] AND NOT i.partial AND
                    (SELECT count(*) = 1 AND max(name) = 'session_id'
                     FROM pragma_index_info(i.name))
            )",
            [],
            |row| row.get(0),
        )?;
        if complete && keyed {
            tx.execute_batch(SCHEMA)?;
            tx.commit()?;
            return Ok(());
        }
        if draft {
            tx.execute_batch("DROP TABLE context_observations")?;
        } else {
            // Unknown development schema: preserve it separately. No
            // history or search statement should depend on its columns.
            let name = format!("context_unrecognized_{}", uuid::Uuid::new_v4().simple());
            tx.execute_batch(&format!(
                "ALTER TABLE context_observations RENAME TO {name}"
            ))?;
        }
    }
    tx.execute_batch(SCHEMA)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn forget(tx: &Transaction<'_>, id: &str) -> Result<bool> {
    if !tx.table_exists(None, "context_observations")? {
        return Ok(false);
    }
    Ok(tx.execute("DELETE FROM context_observations WHERE session_id=?1", [id])? != 0)
}

/// Also purge keys for historical and sleeping sessions on opt-out. The keys
/// live only inside keyed projections. A later opt-in starts with fresh keys.
pub(crate) fn enforce_policy(conn: &Connection, config: ContextConfig) -> Result<()> {
    if (!config.enabled || !config.fingerprints)
        && conn.table_exists(None, "context_observations")?
    {
        conn.execute("UPDATE context_observations SET committed=NULL, staging=NULL, fingerprints=0 WHERE fingerprints<>0", [])?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct Projection {
    version: u32,
    identity: SessionIdentityBinding,
    stamp: TranscriptSourceIdentity,
    key: Option<[u8; 32]>,
    cursor: Cursor,
    state: ContextObservationState,
    discontinuities: u64,
    last_discontinuity_at: Option<DateTime<Utc>>,
}

impl Projection {
    fn compatible(&self, id: &SessionIdentityBinding, stamp: &TranscriptSourceIdentity) -> bool {
        self.version == READER_STATE_VERSION
            && self.identity.runtime == id.runtime
            && self.identity.logical_session_id == id.logical_session_id
            && self.identity.native_session_id == id.native_session_id
            && self.stamp.same_file_inode(stamp)
            && self.key.is_some() == stamp.fingerprints_enabled
    }
}

/// Adapter for a live ACP connection. The caller supplies the authenticated
/// connection identity and marks all pre-Ready updates as replay.
pub fn record_acp_occupancy(
    home: &Path,
    record: AcpOccupancyRecord,
    config: ContextConfig,
    replaying: bool,
) -> Result<bool> {
    if !config.enabled
        || replaying
        || record.window_size_tokens == 0
        || record
            .native_session_id
            .as_deref()
            .is_none_or(str::is_empty)
    {
        return Ok(false);
    }
    let mut index = Index::open_with_context(home, true)?;
    let vault = Vault::open(home)?;
    let tx = index
        .0
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let id = &record.logical_session_id;
    if let Some(old) = read_acp(&tx, &vault, id)?
        && (old.incarnation > record.incarnation
            || (old.incarnation == record.incarnation
                && (old.native_session_id != record.native_session_id
                    || old.observed_at >= record.observed_at)))
    {
        return Ok(false);
    }
    tx.execute(
        "INSERT INTO context_observations(session_id,acp) VALUES(?1,?2)
        ON CONFLICT(session_id) DO UPDATE SET acp=excluded.acp",
        params![id, vault.seal(id, &record)?],
    )?;
    tx.commit()?;
    Ok(true)
}

fn read_acp(conn: &Connection, vault: &Vault, id: &str) -> Result<Option<AcpOccupancyRecord>> {
    let raw = conn
        .query_row(
            "SELECT acp FROM context_observations WHERE session_id=?1 AND acp IS NOT NULL",
            [id],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()?;
    Ok(raw.and_then(|data| vault.decode(id, data)))
}

pub struct RefreshOptions<'a> {
    pub config: ContextConfig,
    pub seat: SessionSeatMetadata,
    pub limits: Limits,
    pub max_batches: usize,
    pub include_history: bool,
    pub requested_windows: &'a [u64],
    pub now: DateTime<Utc>,
}

/// Call from a blocking worker. Daemon callers hold the history lock shared
/// with forget, after revalidating the registered session.
pub fn observe_session(
    home: &Path,
    session: &Session,
    options: RefreshOptions<'_>,
    cancel: impl Fn() -> bool,
) -> Result<SessionContextReport> {
    if !options.config.enabled {
        return Ok(unavailable(session, options, Reason::Disabled));
    }
    observe_session_in(
        home,
        &mut Index::open_with_context(home, true)?.0,
        session,
        options,
        cancel,
        0,
        &mut Progress::Idle,
    )
}

pub(crate) fn unavailable(
    session: &Session,
    options: RefreshOptions<'_>,
    reason: Reason,
) -> SessionContextReport {
    reconcile_report(ReconcileInput {
        identity: &SessionIdentityBinding {
            logical_session_id: session.session_id.clone(),
            runtime: session.runtime,
            incarnation: session.incarnation,
            native_session_id: None,
        },
        seat: options.seat,
        config: options.config,
        native: None,
        acp: None,
        unavailable_reason: Some(reason),
        discontinuities: 0,
        last_discontinuity_at: None,
        include_history: false,
        requested_windows: &[],
    })
}

/// Progress concerns the next scheduling decision only. An old projection
/// may still say more_pending when today's source is busy or unsupported.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Progress {
    Idle,
    Advance,
    Deferred,
}

fn observe_session_in(
    home: &Path,
    conn: &mut Connection,
    session: &Session,
    options: RefreshOptions<'_>,
    cancel: impl Fn() -> bool,
    slice_bytes: u64,
    progress: &mut Progress,
) -> Result<SessionContextReport> {
    let id = &session.session_id;
    let identity = resolve_identity(home, session);
    enforce_policy(conn, options.config)?;
    let report = |p: Option<&Projection>, acp: Option<&AcpOccupancyRecord>, reason| {
        reconcile_report(ReconcileInput {
            identity: &identity,
            seat: options.seat.clone(),
            config: options.config,
            native: p.map(|p| &p.state),
            acp,
            unavailable_reason: reason,
            discontinuities: p.map_or(0, |p| p.discontinuities),
            last_discontinuity_at: p.and_then(|p| p.last_discontinuity_at),
            include_history: options.include_history,
            requested_windows: options.requested_windows,
        })
    };
    if !options.config.enabled {
        return Ok(report(None, None, Some(Reason::Disabled)));
    }
    if cancel() {
        return Ok(report(None, None, Some(Reason::Busy)));
    }

    let vault = Vault::open(home)?;
    // Reserve before loading to serialize observers, including separate DB
    // connections. Never hold the reservation beyond this bounded slice.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let live = read_acp(&tx, &vault, id)?.filter(|a| a.matches_identity(&identity));
    let acp = live.as_ref();
    if session.runtime == Runtime::Acp {
        return Ok(report(
            None,
            acp,
            acp.is_none().then_some(Reason::NativeAcpOnly),
        ));
    }
    // Authorize on every query, including cache hits. Never follow a path
    // obtained from a saved cursor or an IPC argument.
    let authorize = |key| match resolve_authorized_source(home, session, key) {
        Ok(ResolvedSessionSource::Transcript(src)) => Ok(*src),
        Err(reason) => Err(reason),
        _ => Err(Reason::NoTranscriptSource),
    };
    let mut auth = match authorize(None) {
        Ok(a) => a,
        Err(reason) => return Ok(report(None, acp, Some(reason))),
    };
    auth.source_identity.fingerprints_enabled = options.config.fingerprints;
    let raw = tx
        .query_row(
            "SELECT committed,staging FROM context_observations WHERE session_id=?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, Option<Vec<u8>>>(0)?,
                    row.get::<_, Option<Vec<u8>>>(1)?,
                ))
            },
        )
        .optional()?
        .unwrap_or_default();
    let had_prior = raw.0.is_some();
    let staged = raw.1.is_some();
    let decode = |blob| vault.decode::<Projection>(id, blob);
    let prior = raw.0.and_then(decode);
    let staging = raw.1.and_then(decode);
    let compatible = |p: &&Projection| p.compatible(&identity, &auth.source_identity);
    let cached = prior.as_ref().filter(compatible);
    if !staged
        && let Some(p) = cached
        && p.identity.incarnation == identity.incarnation
        && p.stamp.same_version(&auth.source_identity)
        && !p.state.more_pending
    {
        return Ok(report(Some(p), acp, None));
    }
    let mut start = if staged {
        staging.as_ref().filter(compatible)
    } else {
        cached
    };
    let key = if options.config.fingerprints {
        Some(match start.and_then(|p| p.key) {
            Some(key) => key,
            None => random()?,
        })
    } else {
        None
    };
    if let Some(key) = key {
        auth.source = auth.source.fingerprints(key);
    }

    let poll = |src: &super::source::AuthorizedTranscriptSource, start: Option<&Projection>| {
        let fresh = ContextObservationState::new(session.runtime, options.config.fingerprints);
        let empty = Cursor::default();
        let (cursor, state) = start.map_or((&empty, &fresh), |p| (&p.cursor, &p.state));
        let poll = |cursor: &Cursor, state: &ContextObservationState| {
            poll_bounded(
                src,
                cursor,
                state,
                options.limits,
                options.max_batches,
                &cancel,
                options.now,
            )
        };
        let mut outcome = poll(cursor, state)?;
        let mut read = outcome.bytes_read;
        while outcome.more && read < slice_bytes && !cancel() {
            // Keep what was read. The next slice starts at this error.
            let Ok(next) = poll(&outcome.cursor, &outcome.state) else {
                break;
            };
            read = read.saturating_add(next.bytes_read);
            outcome = next;
        }
        Ok(outcome)
    };
    let mut result = poll(&auth, start);
    if matches!(result, Err(Error::Reset | Error::InvalidCursor)) && !cancel() {
        if start.is_some_and(|p| p.state.more_pending && p.stamp == auth.source_identity) {
            // Same file and same unfinished slice. Restarting would just
            // commit the same prefix and schedule it again forever.
            return Ok(report(cached, acp, Some(Reason::UnsupportedSchema)));
        }
        auth = match authorize(key) {
            Ok(a) => a,
            Err(reason) => return Ok(report(None, acp, Some(reason))),
        };
        start = None;
        result = poll(&auth, None);
    }
    let outcome = match result {
        Ok(o) => o,
        Err(err) => {
            let reason = match err {
                Error::SessionMismatch => Reason::SessionMismatch,
                Error::Busy => {
                    *progress = Progress::Deferred;
                    Reason::Busy
                }
                Error::Unsupported => Reason::UnsupportedSchema,
                _ => Reason::SourceUnavailable,
            };
            return Ok(report(
                if reason == Reason::Busy { cached } else { None },
                acp,
                Some(reason),
            ));
        }
    };
    if cancel() {
        return Ok(report(cached, acp, Some(Reason::Busy)));
    }
    let rebuilding = had_prior && (staged || start.is_none());
    let pending = rebuilding && outcome.more;
    let projection = Projection {
        version: READER_STATE_VERSION,
        identity: identity.clone(),
        // Pre-poll stamp only. A concurrent append after EOF must be visible
        // to the next query even if this poll returned more=false.
        stamp: auth.source_identity,
        key,
        cursor: outcome.cursor,
        state: outcome.state,
        discontinuities: prior
            .as_ref()
            .map_or(0, |p| p.discontinuities)
            .saturating_add(u64::from(rebuilding)),
        last_discontinuity_at: if rebuilding {
            Some(options.now)
        } else {
            prior.as_ref().and_then(|p| p.last_discontinuity_at)
        },
    };
    let identified = projection.cursor.session_id() == identity.native_session_id.as_deref();
    if !identified && !outcome.more {
        let mut unavailable = report(None, acp, Some(Reason::MissingIdentity));
        unavailable.quality.pending_tail = projection.state.snapshot.pending;
        unavailable.quality.diagnostics_count = projection.state.snapshot.diagnostics;
        return Ok(unavailable);
    }
    let data = vault.seal(id, &projection)?;
    if pending {
        tx.execute(
            "UPDATE context_observations SET staging=?2, fingerprints=?3 WHERE session_id=?1",
            params![id, data, options.config.fingerprints],
        )?;
    } else {
        tx.execute("INSERT INTO context_observations(session_id, committed, fingerprints) VALUES(?1,?2,?3)
            ON CONFLICT(session_id) DO UPDATE SET committed=excluded.committed, staging=NULL, fingerprints=excluded.fingerprints",
            params![id,data,options.config.fingerprints])?;
    }
    tx.commit()?;
    if outcome.more {
        *progress = Progress::Advance;
    }
    if pending || !identified {
        let mut partial = report(None, acp, Some(Reason::CatchingUp));
        partial.quality.more_pending = true;
        return Ok(partial);
    }
    Ok(report(Some(&projection), acp, None))
}

pub(crate) fn refresh_background_slice(
    home: &Path,
    conn: &mut Connection,
    session: &Session,
    config: ContextConfig,
    cancel: impl Fn() -> bool,
) -> Result<Progress> {
    if !config.enabled || session.runtime == Runtime::Acp {
        return Ok(Progress::Idle);
    }
    let mut progress = Progress::Idle;
    observe_session_in(
        home,
        conn,
        session,
        RefreshOptions {
            config,
            seat: SessionSeatMetadata::default(),
            limits: Limits::default(),
            max_batches: BACKGROUND_MAX_BATCHES,
            include_history: false,
            requested_windows: &[],
            now: Utc::now(),
        },
        cancel,
        BACKGROUND_SLICE_BYTES,
        &mut progress,
    )?;
    Ok(progress)
}
