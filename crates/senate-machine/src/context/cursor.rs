//! Versioned cursor and observation-blob encoding with redacted `Debug`
//! representations.
//!
//! Raw [`agentamer::transcript::Cursor`] state (including internal file anchors
//! and digest bindings) never leaves the persistence boundary. Incompatible
//! reader versions or corrupted blobs decode into `DecodedObservation::Corrupt`
//! so [`super::store`] can atomically rescan from `Cursor::default()` without
//! panicking or losing unrelated ACP occupancy records.

use std::collections::VecDeque;
use std::fmt;

use agentamer::transcript::Cursor;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::observation::{
    CompactionBoundaryRecord, ContextObservationState, READER_STATE_VERSION, StoredDiagnosticsBlob,
    StoredSnapshotBlob, StoredStateParts, StoredToolSummaryBlob, StoredWindowRingBlob,
};
use super::reconcile::AcpOccupancyRecord;
use super::source::TranscriptSourceIdentity;
use crate::session::Runtime;

/// Private wrapper around [`Cursor`] that redacts its internal contents in
/// `Debug` logs.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct SealedCursor(pub(crate) Cursor);

impl fmt::Debug for SealedCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedCursor")
            .field("has_session", &self.0.session_id().is_some())
            .finish()
    }
}

/// Private per-session 32-byte HMAC key wrapper whose `Debug` output never
/// prints key material.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SessionFingerprintKey(pub(crate) [u8; 32]);

impl SessionFingerprintKey {
    pub fn generate() -> anyhow::Result<Self> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("getrandom failed: {e}"))?;
        Ok(Self(bytes))
    }

    pub fn from_slice(raw: &[u8]) -> Option<Self> {
        let arr: [u8; 32] = raw.try_into().ok()?;
        Some(Self(arr))
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for SessionFingerprintKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionFingerprintKey([REDACTED])")
    }
}

/// Raw SQLite column values for one `context_observations` row.
pub(crate) struct EncodedRow {
    pub session_id: String,
    pub native_session_id: Option<String>,
    pub runtime: String,
    pub incarnation: i64,
    pub reader_version: i64,
    pub source_stamp: Option<Vec<u8>>,
    pub cursor: Option<Vec<u8>>,
    pub snapshot: Vec<u8>,
    pub boundaries: Vec<u8>,
    pub window_ring: Vec<u8>,
    pub tool_summary: Vec<u8>,
    pub diagnostics: Vec<u8>,
    pub acp_occupancy: Option<Vec<u8>>,
    pub updated_at: i64,
    pub last_discontinuity_at: Option<i64>,
    pub discontinuities: i64,
}

/// Decoded in-memory representation of a committed `context_observations` row.
#[derive(Clone)]
pub struct StoredObservation {
    pub session_id: String,
    pub native_session_id: Option<String>,
    pub runtime: Runtime,
    pub incarnation: u64,
    pub source_stamp: Option<TranscriptSourceIdentity>,
    pub cursor: Option<SealedCursor>,
    pub state: Option<ContextObservationState>,
    pub acp_occupancy: Option<AcpOccupancyRecord>,
    pub updated_at: DateTime<Utc>,
    pub last_discontinuity_at: Option<DateTime<Utc>>,
    pub discontinuities: u64,
}

/// Outcome of decoding a `context_observations` row from SQLite.
pub(crate) enum DecodedObservation {
    Valid(Box<StoredObservation>),
    /// Incompatible `reader_version` or corrupted serialized blob. Retains
    /// salvageable discontinuity count and ACP occupancy so an atomic rescan
    /// preserves discontinuity monotonicity and live ACP state.
    Corrupt {
        discontinuities: u64,
        last_discontinuity_at: Option<DateTime<Utc>>,
        acp_occupancy: Option<AcpOccupancyRecord>,
    },
}

pub(crate) fn encode_row(obs: &StoredObservation) -> anyhow::Result<EncodedRow> {
    let source_stamp = obs
        .source_stamp
        .as_ref()
        .map(serde_json::to_vec)
        .transpose()?;
    let cursor = obs.cursor.as_ref().map(serde_json::to_vec).transpose()?;
    let (snapshot, boundaries, window_ring, tool_summary, diagnostics) = match &obs.state {
        Some(state) => {
            let parts = state.to_stored_parts();
            (
                serde_json::to_vec(&parts.snapshot)?,
                serde_json::to_vec(&parts.boundaries)?,
                serde_json::to_vec(&parts.window_ring)?,
                serde_json::to_vec(&parts.tool_summary)?,
                serde_json::to_vec(&parts.diagnostics)?,
            )
        }
        None => (
            b"{}".to_vec(),
            b"[]".to_vec(),
            b"{}".to_vec(),
            b"{}".to_vec(),
            b"{}".to_vec(),
        ),
    };
    let acp_occupancy = obs
        .acp_occupancy
        .as_ref()
        .map(serde_json::to_vec)
        .transpose()?;

    Ok(EncodedRow {
        session_id: obs.session_id.clone(),
        native_session_id: obs.native_session_id.clone(),
        runtime: obs.runtime.as_str().to_owned(),
        incarnation: i64::try_from(obs.incarnation).unwrap_or(i64::MAX),
        reader_version: i64::from(READER_STATE_VERSION),
        source_stamp,
        cursor,
        snapshot,
        boundaries,
        window_ring,
        tool_summary,
        diagnostics,
        acp_occupancy,
        updated_at: obs.updated_at.timestamp_millis(),
        last_discontinuity_at: obs.last_discontinuity_at.map(|t| t.timestamp_millis()),
        discontinuities: i64::try_from(obs.discontinuities).unwrap_or(i64::MAX),
    })
}

pub(crate) fn decode_row(raw: EncodedRow) -> DecodedObservation {
    let discontinuities = u64::try_from(raw.discontinuities).unwrap_or(0);
    let last_discontinuity_at = raw
        .last_discontinuity_at
        .and_then(DateTime::<Utc>::from_timestamp_millis);
    let acp_occupancy = raw
        .acp_occupancy
        .as_deref()
        .and_then(|bytes| serde_json::from_slice::<AcpOccupancyRecord>(bytes).ok());

    let corrupt = || DecodedObservation::Corrupt {
        discontinuities,
        last_discontinuity_at,
        acp_occupancy: acp_occupancy.clone(),
    };

    if raw.reader_version != i64::from(READER_STATE_VERSION) {
        return corrupt();
    }
    let Some(runtime) = Runtime::parse(&raw.runtime) else {
        return corrupt();
    };
    let Ok(incarnation) = u64::try_from(raw.incarnation) else {
        return corrupt();
    };
    let Some(updated_at) = DateTime::<Utc>::from_timestamp_millis(raw.updated_at) else {
        return corrupt();
    };

    // If an `acp_occupancy` column was present (`IS NOT NULL`) and failed to
    // parse, treat the row as corrupt rather than silently dropping it.
    if raw.acp_occupancy.is_some() && acp_occupancy.is_none() {
        return corrupt();
    }

    let source_stamp = match raw.source_stamp.as_deref() {
        Some(bytes) => match serde_json::from_slice::<TranscriptSourceIdentity>(bytes) {
            Ok(s) => Some(s),
            Err(_) => return corrupt(),
        },
        None => None,
    };

    let cursor = match raw.cursor.as_deref() {
        Some(bytes) => match serde_json::from_slice::<SealedCursor>(bytes) {
            Ok(c) => Some(c),
            Err(_) => return corrupt(),
        },
        None => None,
    };

    // Either both cursor & source_stamp are present (native transcript row) or
    // both are absent (ACP-only row).
    if source_stamp.is_some() != cursor.is_some() {
        return corrupt();
    }

    let state = if cursor.is_some() {
        let Ok(snapshot) = serde_json::from_slice::<StoredSnapshotBlob>(&raw.snapshot) else {
            return corrupt();
        };
        let Ok(boundaries) =
            serde_json::from_slice::<VecDeque<CompactionBoundaryRecord>>(&raw.boundaries)
        else {
            return corrupt();
        };
        let Ok(window_ring) = serde_json::from_slice::<StoredWindowRingBlob>(&raw.window_ring)
        else {
            return corrupt();
        };
        let Ok(tool_summary) = serde_json::from_slice::<StoredToolSummaryBlob>(&raw.tool_summary)
        else {
            return corrupt();
        };
        let Ok(diagnostics) = serde_json::from_slice::<StoredDiagnosticsBlob>(&raw.diagnostics)
        else {
            return corrupt();
        };
        Some(ContextObservationState::from_stored_parts(
            StoredStateParts {
                snapshot,
                boundaries,
                window_ring,
                tool_summary,
                diagnostics,
            },
        ))
    } else {
        if raw.snapshot != b"{}"
            || raw.boundaries != b"[]"
            || raw.window_ring != b"{}"
            || raw.tool_summary != b"{}"
            || raw.diagnostics != b"{}"
        {
            return corrupt();
        }
        None
    };

    DecodedObservation::Valid(Box::new(StoredObservation {
        session_id: raw.session_id,
        native_session_id: raw.native_session_id,
        runtime,
        incarnation,
        source_stamp,
        cursor,
        state,
        acp_occupancy,
        updated_at,
        last_discontinuity_at,
        discontinuities,
    }))
}
