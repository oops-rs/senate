//! Atomic SQLite persistence, discontinuity recovery, keyed fingerprint
//! lifecycle, and retention integration for session context observations.
//!
//! Stored inside `<SENATE_HOME>/history/session-search.sqlite` (inheriting
//! `0o700` directory, `0o600` file, `SQLITE_OPEN_NOFOLLOW`,
//! `PRAGMA journal_mode = WAL`, `PRAGMA secure_delete = ON`, and
//! `PRAGMA auto_vacuum = INCREMENTAL`).
//!
//! Invariants:
//! 1. `(cursor, snapshot, boundaries, window_ring, tool_summary, diagnostics,
//!    source_stamp, updated_at)` are committed together in ONE `BEGIN IMMEDIATE`
//!    SQLite transaction. A cursor is NEVER advanced before its derived
//!    aggregates are durably committed.
//! 2. On `Error::Reset`, `Error::InvalidCursor`, incompatible `reader_version`,
//!    fingerprint-mode change, or corrupted row blobs: the existing committed
//!    row remains untouched while a fresh staging scan runs from
//!    `Cursor::default()`, incrementing `discontinuities` and atomically
//!    replacing that session's row in a single `INSERT OR REPLACE` transaction.
//! 3. `state.db`, committee logs, delivery claims, task records, and
//!    application checkpoints are NEVER touched during observation or rescan.

use std::path::Path;

use agentamer::transcript::{Cursor, Error as TranscriptError, Limits};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::cursor::{
    DecodedObservation, EncodedRow, SealedCursor, SessionFingerprintKey, StoredObservation,
    decode_row, encode_row,
};
use super::observation::{ContextObservationState, ContextUnavailableReason, poll_bounded};
use super::reconcile::{
    AcpOccupancyRecord, ReconcileInput, SessionContextReport, SessionSeatMetadata, reconcile_report,
};
use super::source::{
    AuthorizedTranscriptSource, ResolvedSessionSource, TranscriptSourceIdentity,
    resolve_authorized_source, resolve_identity,
};
use crate::config::ContextConfig;
use crate::session::{Runtime, Session};
use crate::timeline::Index;

/// Default maximum poll batches executed during one on-demand query refresh
/// (`64 * 16 MiB` = up to `1 GiB` upper bound while yielding cleanly on cancel).
pub const ON_DEMAND_MAX_BATCHES: usize = 64;

/// Maximum poll batches executed per active session during one background
/// `"senate-history"` coalesced refresh slice.
pub const BACKGROUND_MAX_BATCHES: usize = 4;

/// Additive SQLite schema for context observations and per-session HMAC keys.
pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS context_observations (
        session_id TEXT PRIMARY KEY,
        native_session_id TEXT,
        runtime TEXT NOT NULL,
        incarnation INTEGER NOT NULL,
        reader_version INTEGER NOT NULL,
        source_stamp BLOB,
        cursor BLOB,
        snapshot BLOB NOT NULL,
        boundaries BLOB NOT NULL,
        window_ring BLOB NOT NULL,
        tool_summary BLOB NOT NULL,
        diagnostics BLOB NOT NULL,
        acp_occupancy BLOB,
        updated_at INTEGER NOT NULL,
        last_discontinuity_at INTEGER,
        discontinuities INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE IF NOT EXISTS context_keys (
        session_id TEXT PRIMARY KEY,
        hmac_key BLOB NOT NULL,
        created_at INTEGER NOT NULL
    );
";

/// Delete all persisted context observation state and HMAC keys for `session_id`
/// inside an active deletion/retention transaction (`timeline::Index::remove` /
/// `retain`).
pub(crate) fn forget(tx: &Transaction<'_>, session_id: &str) -> anyhow::Result<bool> {
    let obs = tx.execute(
        "DELETE FROM context_observations WHERE session_id = ?1",
        [session_id],
    )?;
    let keys = tx.execute(
        "DELETE FROM context_keys WHERE session_id = ?1",
        [session_id],
    )?;
    Ok(obs != 0 || keys != 0)
}

fn load_raw_row(conn: &Connection, session_id: &str) -> rusqlite::Result<Option<EncodedRow>> {
    conn.query_row(
        "SELECT session_id, native_session_id, runtime, incarnation, reader_version,
                source_stamp, cursor, snapshot, boundaries, window_ring, tool_summary,
                diagnostics, acp_occupancy, updated_at, last_discontinuity_at, discontinuities
         FROM context_observations
         WHERE session_id = ?1",
        [session_id],
        |row| {
            Ok(EncodedRow {
                session_id: row.get(0)?,
                native_session_id: row.get(1)?,
                runtime: row.get(2)?,
                incarnation: row.get(3)?,
                reader_version: row.get(4)?,
                source_stamp: row.get(5)?,
                cursor: row.get(6)?,
                snapshot: row.get(7)?,
                boundaries: row.get(8)?,
                window_ring: row.get(9)?,
                tool_summary: row.get(10)?,
                diagnostics: row.get(11)?,
                acp_occupancy: row.get(12)?,
                updated_at: row.get(13)?,
                last_discontinuity_at: row.get(14)?,
                discontinuities: row.get(15)?,
            })
        },
    )
    .optional()
}

pub(crate) fn load_observation(
    conn: &Connection,
    session_id: &str,
) -> anyhow::Result<Option<DecodedObservation>> {
    Ok(load_raw_row(conn, session_id)?.map(decode_row))
}

fn write_observation(tx: &Transaction<'_>, obs: &StoredObservation) -> anyhow::Result<()> {
    let enc = encode_row(obs)?;
    tx.execute(
        "INSERT OR REPLACE INTO context_observations (
            session_id, native_session_id, runtime, incarnation, reader_version,
            source_stamp, cursor, snapshot, boundaries, window_ring, tool_summary,
            diagnostics, acp_occupancy, updated_at, last_discontinuity_at, discontinuities
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            enc.session_id,
            enc.native_session_id,
            enc.runtime,
            enc.incarnation,
            enc.reader_version,
            enc.source_stamp,
            enc.cursor,
            enc.snapshot,
            enc.boundaries,
            enc.window_ring,
            enc.tool_summary,
            enc.diagnostics,
            enc.acp_occupancy,
            enc.updated_at,
            enc.last_discontinuity_at,
            enc.discontinuities,
        ],
    )?;
    Ok(())
}

fn load_or_create_fingerprint_key(
    conn: &mut Connection,
    session_id: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<SessionFingerprintKey> {
    let existing: Option<Vec<u8>> = conn
        .query_row(
            "SELECT hmac_key FROM context_keys WHERE session_id = ?1",
            [session_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(bytes) = existing
        && let Some(key) = SessionFingerprintKey::from_slice(&bytes)
    {
        return Ok(key);
    }
    let fresh = SessionFingerprintKey::generate()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT OR REPLACE INTO context_keys (session_id, hmac_key, created_at)
         VALUES (?1, ?2, ?3)",
        params![
            session_id,
            fresh.as_bytes().as_slice(),
            now.timestamp_millis()
        ],
    )?;
    tx.commit()?;
    Ok(fresh)
}

/// Rotate the per-session 32-byte HMAC fingerprint key for `session_id`.
/// The subsequent observation poll automatically detects the changed key
/// binding and rebuilds cleanly from `Cursor::default()`.
pub fn rotate_fingerprint_key(
    home: &Path,
    session_id: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let mut index = Index::open(home)?;
    let fresh = SessionFingerprintKey::generate()?;
    let tx = index
        .0
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT OR REPLACE INTO context_keys (session_id, hmac_key, created_at)
         VALUES (?1, ?2, ?3)",
        params![
            session_id,
            fresh.as_bytes().as_slice(),
            now.timestamp_millis()
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Record a live ACP context occupancy observation (`usage_update`).
///
/// Replayed events (`replaying == true`) are ignored so session restoration
/// replay never alters freshness timestamps or incurs synthetic activity.
pub fn record_acp_occupancy(
    home: &Path,
    record: AcpOccupancyRecord,
    config: ContextConfig,
    replaying: bool,
) -> anyhow::Result<bool> {
    if !config.enabled || replaying || record.window_size_tokens == 0 {
        return Ok(false);
    }
    let mut index = Index::open(home)?;
    record_acp_occupancy_in(&mut index.0, record)
}

pub(crate) fn record_acp_occupancy_in(
    conn: &mut Connection,
    record: AcpOccupancyRecord,
) -> anyhow::Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let prior = load_raw_row(&tx, &record.logical_session_id)?.map(decode_row);
    let updated = match prior {
        Some(DecodedObservation::Valid(mut obs)) => {
            // Preserve native transcript observations when compatible; update
            // incarnation and live ACP occupancy atomically.
            let native_compatible = obs
                .native_session_id
                .as_ref()
                .zip(record.native_session_id.as_ref())
                .is_none_or(|(a, b)| a == b);
            obs.incarnation = record.incarnation;
            if record.native_session_id.is_some()
                && (obs.native_session_id.is_none() || native_compatible)
            {
                obs.native_session_id = record.native_session_id.clone();
            }
            if !native_compatible {
                // Unrelated native conversation: drop incompatible native cursor
                // rather than merging distinct conversations.
                obs.source_stamp = None;
                obs.cursor = None;
                obs.state = None;
                obs.discontinuities = obs.discontinuities.saturating_add(1);
                obs.last_discontinuity_at = Some(record.observed_at);
            }
            obs.updated_at = record.observed_at;
            obs.acp_occupancy = Some(record);
            *obs
        }
        Some(DecodedObservation::Corrupt {
            discontinuities,
            last_discontinuity_at,
            ..
        }) => StoredObservation {
            session_id: record.logical_session_id.clone(),
            native_session_id: record.native_session_id.clone(),
            runtime: Runtime::Acp,
            incarnation: record.incarnation,
            source_stamp: None,
            cursor: None,
            state: None,
            updated_at: record.observed_at,
            last_discontinuity_at,
            discontinuities,
            acp_occupancy: Some(record),
        },
        None => StoredObservation {
            session_id: record.logical_session_id.clone(),
            native_session_id: record.native_session_id.clone(),
            runtime: Runtime::Acp,
            incarnation: record.incarnation,
            source_stamp: None,
            cursor: None,
            state: None,
            updated_at: record.observed_at,
            last_discontinuity_at: None,
            discontinuities: 0,
            acp_occupancy: Some(record),
        },
    };
    write_observation(&tx, &updated)?;
    tx.commit()?;
    Ok(true)
}

/// Options controlling one synchronous observation refresh pass.
pub struct RefreshOptions<'a> {
    pub config: ContextConfig,
    pub seat: SessionSeatMetadata,
    pub limits: Limits,
    pub max_batches: usize,
    pub include_history: bool,
    pub requested_windows: &'a [u64],
    pub now: DateTime<Utc>,
}

/// Refresh context observation for `session` using `home`'s private
/// `session-search.sqlite` store and return the reconciled
/// [`SessionContextReport`].
///
/// Must be called on a blocking worker (`spawn_blocking` or `"senate-history"`).
/// Performs zero disk or SQLite work when `options.config.enabled == false`,
/// and zero transcript reads when the source stamp is unchanged and complete.
pub fn observe_session(
    home: &Path,
    session: &Session,
    options: RefreshOptions<'_>,
    cancel: impl Fn() -> bool,
) -> anyhow::Result<SessionContextReport> {
    let identity = resolve_identity(home, session);
    if !options.config.enabled {
        return Ok(reconcile_report(ReconcileInput {
            identity: &identity,
            seat: options.seat,
            config: options.config,
            native: None,
            acp: None,
            unavailable_reason: Some(ContextUnavailableReason::Disabled),
            discontinuities: 0,
            last_discontinuity_at: None,
            include_history: options.include_history,
            requested_windows: options.requested_windows,
        }));
    }

    let mut index = Index::open(home)?;
    observe_session_in(home, &mut index.0, session, options, cancel)
}

pub(crate) fn observe_session_in(
    home: &Path,
    conn: &mut Connection,
    session: &Session,
    options: RefreshOptions<'_>,
    cancel: impl Fn() -> bool,
) -> anyhow::Result<SessionContextReport> {
    let identity = resolve_identity(home, session);
    if !options.config.enabled {
        return Ok(reconcile_report(ReconcileInput {
            identity: &identity,
            seat: options.seat,
            config: options.config,
            native: None,
            acp: None,
            unavailable_reason: Some(ContextUnavailableReason::Disabled),
            discontinuities: 0,
            last_discontinuity_at: None,
            include_history: options.include_history,
            requested_windows: options.requested_windows,
        }));
    }

    // Enforce fingerprint policy: if fingerprints are disabled, wipe any stored
    // key for this session immediately so keys are never retained past opt-out.
    let fp_key = if options.config.fingerprints {
        Some(*load_or_create_fingerprint_key(conn, &session.session_id, options.now)?.as_bytes())
    } else {
        conn.execute(
            "DELETE FROM context_keys WHERE session_id = ?1",
            [&session.session_id],
        )?;
        None
    };

    let existing = load_observation(conn, &session.session_id)?;
    let (prior_valid, mut discontinuities, mut last_discontinuity_at, prior_acp, was_corrupt) =
        match existing {
            Some(DecodedObservation::Valid(obs)) => {
                let d = obs.discontinuities;
                let last_d = obs.last_discontinuity_at;
                let acp = obs.acp_occupancy.clone();
                (Some(*obs), d, last_d, acp, false)
            }
            Some(DecodedObservation::Corrupt {
                discontinuities,
                last_discontinuity_at,
                acp_occupancy,
            }) => (
                None,
                discontinuities,
                last_discontinuity_at,
                acp_occupancy,
                true,
            ),
            None => (None, 0, None, None, false),
        };

    // Fast path for unchanged, already-complete transcript sources: check
    // symlink_metadata stamps before opening any transcript file.
    if !was_corrupt
        && let Some(obs) = prior_valid.as_ref()
        && obs.runtime == session.runtime
        && obs.native_session_id == identity.native_session_id
        && let (Some(saved_stamp), Some(saved_state)) = (&obs.source_stamp, &obs.state)
        && saved_stamp.fingerprints_enabled == options.config.fingerprints
        && !saved_state.more_pending
        && !saved_state.snapshot.pending
        && let Ok(current_peek) = TranscriptSourceIdentity::peek(
            saved_stamp.path.clone(),
            session.runtime,
            options.config.fingerprints,
        )
        && saved_stamp.same_version(&current_peek)
    {
        return Ok(reconcile_report(ReconcileInput {
            identity: &identity,
            seat: options.seat,
            config: options.config,
            native: Some(saved_state),
            acp: prior_acp.as_ref(),
            unavailable_reason: None,
            discontinuities,
            last_discontinuity_at,
            include_history: options.include_history,
            requested_windows: options.requested_windows,
        }));
    }

    let resolved = match resolve_authorized_source(home, session, fp_key) {
        Ok(resolved) => resolved,
        Err(reason) => {
            if was_corrupt {
                // Repair corrupted row without fabricating observations.
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                forget(&tx, &session.session_id)?;
                if let Some(acp) = prior_acp.clone() {
                    write_observation(
                        &tx,
                        &StoredObservation {
                            session_id: session.session_id.clone(),
                            native_session_id: identity.native_session_id.clone(),
                            runtime: session.runtime,
                            incarnation: session.incarnation,
                            source_stamp: None,
                            cursor: None,
                            state: None,
                            acp_occupancy: Some(acp),
                            updated_at: options.now,
                            last_discontinuity_at: Some(options.now),
                            discontinuities: discontinuities.saturating_add(1),
                        },
                    )?;
                }
                tx.commit()?;
            }
            return Ok(reconcile_report(ReconcileInput {
                identity: &identity,
                seat: options.seat,
                config: options.config,
                native: prior_valid.as_ref().and_then(|o| o.state.as_ref()),
                acp: prior_acp.as_ref(),
                unavailable_reason: Some(reason),
                discontinuities,
                last_discontinuity_at,
                include_history: options.include_history,
                requested_windows: options.requested_windows,
            }));
        }
    };

    let authorized = match resolved {
        ResolvedSessionSource::AcpOnly(acp_id) => {
            let reason = prior_acp
                .as_ref()
                .filter(|acp| acp.matches_identity(&acp_id))
                .is_none()
                .then_some(ContextUnavailableReason::NativeAcpOnly);
            return Ok(reconcile_report(ReconcileInput {
                identity: &acp_id,
                seat: options.seat,
                config: options.config,
                native: None,
                acp: prior_acp.as_ref(),
                unavailable_reason: reason,
                discontinuities,
                last_discontinuity_at,
                include_history: options.include_history,
                requested_windows: options.requested_windows,
            }));
        }
        ResolvedSessionSource::Transcript(auth) => *auth,
    };

    // Determine whether we can resume incrementally from the committed cursor or
    // must rebuild cleanly from `Cursor::default()`.
    let mut must_reset_from_zero = was_corrupt;
    let mut had_prior_native = was_corrupt;

    let (start_cursor, start_state) = match prior_valid.as_ref() {
        Some(obs) => {
            had_prior_native = obs.cursor.is_some();
            let same_identity = obs.runtime == authorized.identity.runtime
                && obs.native_session_id == authorized.identity.native_session_id;
            let same_fp_policy = obs
                .source_stamp
                .as_ref()
                .is_some_and(|s| s.fingerprints_enabled == options.config.fingerprints);
            let same_inode = obs
                .source_stamp
                .as_ref()
                .is_some_and(|s| s.same_file_inode(&authorized.source_identity));
            match (&obs.cursor, &obs.state) {
                (Some(cur), Some(st)) if same_identity && same_fp_policy && same_inode => {
                    (cur.0.clone(), st.clone())
                }
                (Some(_), _) => {
                    must_reset_from_zero = true;
                    (
                        Cursor::default(),
                        ContextObservationState::new(
                            authorized.identity.runtime,
                            authorized.source_identity.fingerprints_enabled,
                        ),
                    )
                }
                (None, _) => (
                    Cursor::default(),
                    ContextObservationState::new(
                        authorized.identity.runtime,
                        authorized.source_identity.fingerprints_enabled,
                    ),
                ),
            }
        }
        None => (
            Cursor::default(),
            ContextObservationState::new(
                authorized.identity.runtime,
                authorized.source_identity.fingerprints_enabled,
            ),
        ),
    };

    if must_reset_from_zero && had_prior_native {
        discontinuities = discontinuities.saturating_add(1);
        last_discontinuity_at = Some(options.now);
    }

    let outcome = match poll_bounded(
        &authorized,
        &start_cursor,
        &start_state,
        options.limits,
        options.max_batches,
        &cancel,
        options.now,
    ) {
        Ok(outcome) => outcome,
        Err(TranscriptError::Reset | TranscriptError::InvalidCursor) => {
            // Reset protocol (Section 29):
            // 1. Existing committed SQLite row is still untouched.
            // 2. Re-authorize source path & native session expectation.
            // 3. Rebuild from `Cursor::default()` into fresh staging state.
            let reauthorized = match resolve_authorized_source(home, session, fp_key) {
                Ok(ResolvedSessionSource::Transcript(auth)) => *auth,
                Ok(ResolvedSessionSource::AcpOnly(_)) => {
                    return Err(anyhow::anyhow!("unexpected ACP source during reset"));
                }
                Err(reason) => {
                    return Ok(reconcile_report(ReconcileInput {
                        identity: &authorized.identity,
                        seat: options.seat,
                        config: options.config,
                        native: prior_valid.as_ref().and_then(|o| o.state.as_ref()),
                        acp: prior_acp.as_ref(),
                        unavailable_reason: Some(reason),
                        discontinuities,
                        last_discontinuity_at,
                        include_history: options.include_history,
                        requested_windows: options.requested_windows,
                    }));
                }
            };
            if !must_reset_from_zero {
                discontinuities = discontinuities.saturating_add(1);
                last_discontinuity_at = Some(options.now);
            }
            match rebuild_after_reset(
                &reauthorized,
                options.limits,
                options.max_batches,
                &cancel,
                options.now,
            ) {
                Ok(rebuilt) => rebuilt,
                Err(err) => {
                    return Ok(report_poll_error(
                        err,
                        &authorized.identity,
                        options,
                        prior_valid.as_ref().and_then(|o| o.state.as_ref()),
                        prior_acp.as_ref(),
                        discontinuities,
                        last_discontinuity_at,
                    ));
                }
            }
        }
        Err(err) => {
            return Ok(report_poll_error(
                err,
                &authorized.identity,
                options,
                prior_valid.as_ref().and_then(|o| o.state.as_ref()),
                prior_acp.as_ref(),
                discontinuities,
                last_discontinuity_at,
            ));
        }
    };

    // Refresh post-poll source stamp so an immediate follow-up query sees the
    // exact committed file stamp and performs zero redundant polls.
    let final_stamp = TranscriptSourceIdentity::peek(
        authorized.source_identity.path.clone(),
        authorized.identity.runtime,
        authorized.source_identity.fingerprints_enabled,
    )
    .unwrap_or_else(|_| authorized.source_identity.clone());

    let committed = StoredObservation {
        session_id: authorized.identity.logical_session_id.clone(),
        native_session_id: authorized
            .identity
            .native_session_id
            .clone()
            .or_else(|| outcome.state.snapshot.session_id.clone()),
        runtime: authorized.identity.runtime,
        incarnation: authorized.identity.incarnation,
        source_stamp: Some(final_stamp),
        cursor: Some(SealedCursor(outcome.cursor)),
        state: Some(outcome.state),
        acp_occupancy: prior_acp,
        updated_at: options.now,
        last_discontinuity_at,
        discontinuities,
    };

    // Commit cursor + derived aggregates + source stamp + discontinuity count
    // together in ONE atomic SQLite transaction.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !options.config.fingerprints {
        tx.execute(
            "DELETE FROM context_keys WHERE session_id = ?1",
            [&session.session_id],
        )?;
    }
    write_observation(&tx, &committed)?;
    tx.commit()?;

    Ok(reconcile_report(ReconcileInput {
        identity: &authorized.identity,
        seat: options.seat,
        config: options.config,
        native: committed.state.as_ref(),
        acp: committed.acp_occupancy.as_ref(),
        unavailable_reason: None,
        discontinuities: committed.discontinuities,
        last_discontinuity_at: committed.last_discontinuity_at,
        include_history: options.include_history,
        requested_windows: options.requested_windows,
    }))
}

fn rebuild_after_reset(
    authorized: &AuthorizedTranscriptSource,
    limits: Limits,
    max_batches: usize,
    cancel: &impl Fn() -> bool,
    now: DateTime<Utc>,
) -> Result<super::observation::PollOutcome, TranscriptError> {
    let fresh = ContextObservationState::new(
        authorized.identity.runtime,
        authorized.source_identity.fingerprints_enabled,
    );
    poll_bounded(
        authorized,
        &Cursor::default(),
        &fresh,
        limits,
        max_batches,
        cancel,
        now,
    )
}

fn report_poll_error(
    err: TranscriptError,
    identity: &super::source::SessionIdentityBinding,
    options: RefreshOptions<'_>,
    cached_native: Option<&ContextObservationState>,
    cached_acp: Option<&AcpOccupancyRecord>,
    discontinuities: u64,
    last_discontinuity_at: Option<DateTime<Utc>>,
) -> SessionContextReport {
    let reason = match err {
        TranscriptError::Busy => ContextUnavailableReason::Busy,
        TranscriptError::Unsupported => ContextUnavailableReason::UnsupportedSchema,
        TranscriptError::SessionMismatch => ContextUnavailableReason::SessionMismatch,
        _ => ContextUnavailableReason::SourceUnavailable,
    };
    // On `SessionMismatch`, never expose stale cached data from a mismatched
    // source; on `Busy`, preserve and serve the last committed state with the
    // `Busy` diagnostic.
    let native = (reason != ContextUnavailableReason::SessionMismatch)
        .then_some(cached_native)
        .flatten();
    reconcile_report(ReconcileInput {
        identity,
        seat: options.seat,
        config: options.config,
        native,
        acp: cached_acp,
        unavailable_reason: Some(reason),
        discontinuities,
        last_discontinuity_at,
        include_history: options.include_history,
        requested_windows: options.requested_windows,
    })
}

/// Coalesced background refresh of one active (non-hibernated) session from the
/// low-priority `"senate-history"` worker. Returns `true` if more batches remain.
pub(crate) fn refresh_background_slice(
    home: &Path,
    conn: &mut Connection,
    session: &Session,
    config: ContextConfig,
    cancel: impl Fn() -> bool,
) -> anyhow::Result<bool> {
    if !config.enabled || session.runtime == Runtime::Acp {
        return Ok(false);
    }
    let report = observe_session_in(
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
    )?;
    Ok(report.quality.more_pending)
}
