//! Control-plane journal. Only the daemon's appointment writer opens this table.
//! The answer and the state shown to the Speaker are durable before application.
use super::*;
use crate::ipc::{AppointmentCard, AppointmentState, IpcError};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Identity {
    pub id: String,
    pub incarnation: u64,
    pub senator: SenatorName,
    pub machine: String,
    pub device: Option<String>,
}

/// Exact SINS precondition sealed when the question was composed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Expected {
    Chair(senate_core::ChairState),
    Secretary(senate_core::api::ScopeState),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Record {
    pub card: AppointmentCard,
    pub requester: Option<Identity>,
    /// Distinguish removing the last committee from removing all.
    #[serde(default)]
    pub removal_target: Option<CommitteeId>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub alias: Option<String>,
    pub owner: String,
    pub term: String,
    pub before: Expected,
    #[serde(default)]
    pub recorded: bool,
    #[serde(default)]
    pub sent: bool,
    /// The card carries the role and the journal stores the untranslated note.
    /// Keep the full normalized request before subtracting existing coverage.
    #[serde(default)]
    pub asked: Option<Vec<CommitteeId>>,
    pub approving_session: Option<Identity>,
}

impl Store {
    fn appointment_rows(
        &self,
        sql: &str,
        args: impl rusqlite::Params,
    ) -> Result<Vec<Record>, IpcError> {
        let conn = self.conn();
        // The connection lock serializes initialization. Keep unused homes
        // untouched and only mark the schema ready after all indexes exist.
        if self.appointment_schema.get().is_none() {
            conn.execute_batch("CREATE TABLE IF NOT EXISTS appointments(
            id TEXT PRIMARY KEY, pending INTEGER NOT NULL, refused_at INTEGER, record TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS appointment_pending ON appointments(pending,refused_at);
            CREATE INDEX IF NOT EXISTS appointment_refused ON appointments(refused_at) WHERE refused_at IS NOT NULL;
            CREATE INDEX IF NOT EXISTS appointment_block ON appointments(json_extract(record,'$.requester.id'),refused_at)
             WHERE pending=1 AND refused_at IS NOT NULL;").map_err(IpcError::internal)?;
            let _ = self.appointment_schema.set(());
        }
        let mut query = conn.prepare_cached(sql).map_err(IpcError::internal)?;
        let rows = query
            .query_map(args, |r| r.get::<_, String>(0))
            .map_err(IpcError::internal)?;
        rows.map(|row| {
            serde_json::from_str(&row.map_err(IpcError::internal)?).map_err(IpcError::internal)
        })
        .collect()
    }

    pub(crate) fn appointment(&self, id: &EventId) -> Result<Option<Record>, IpcError> {
        Ok(self
            .appointment_rows(
                "SELECT record FROM appointments WHERE id=?1",
                [id.to_string()],
            )?
            .pop())
    }

    /// Every record, settled ones too.
    #[cfg(all(test, unix))]
    pub(crate) fn all_appointments(&self) -> Result<Vec<Record>, IpcError> {
        self.appointment_rows("SELECT record FROM appointments ORDER BY id", [])
    }

    pub(crate) fn active_appointments(&self) -> Result<Vec<Record>, IpcError> {
        self.appointment_rows(
            "SELECT record FROM appointments WHERE pending=1 AND refused_at IS NULL ORDER BY id",
            [],
        )
    }

    // Older blocks matter only for this session. Recent refusals, even
    // released ones, inform the Speaker about overlapping requests.
    pub(crate) fn appointment_refusals(
        &self,
        id: &str,
        since: i64,
    ) -> Result<Vec<Record>, IpcError> {
        self.appointment_rows(
            "SELECT record FROM appointments WHERE refused_at>=?1
            UNION ALL SELECT record FROM appointments WHERE pending=1 AND refused_at IS NOT NULL
              AND json_extract(record,'$.requester.id')=?2 AND refused_at<?1",
            params![since, id],
        )
    }

    pub(crate) fn save_appointment(&self, record: &Record) -> Result<(), IpcError> {
        let card = &record.card;
        let refused = card.state == AppointmentState::Refused && record.requester.is_some();
        let pending = matches!(
            card.state,
            AppointmentState::Open | AppointmentState::Approved
        ) || (refused && card.retry_allowed_by.is_none());
        let at = card.decided_at.filter(|_| refused).map(|t| t.timestamp());
        let body = serde_json::to_string(record).map_err(IpcError::internal)?;
        self.conn()
            .execute(
                "INSERT INTO appointments VALUES(?1,?2,?3,?4)
            ON CONFLICT(id) DO UPDATE SET pending=?2,refused_at=?3,record=?4",
                params![card.id.to_string(), pending, at, body],
            )
            .map_err(IpcError::internal)?;
        Ok(())
    }
}

#[cfg(test)]
impl Store {
    pub(crate) fn has_appointment_table(&self) -> bool {
        self.conn()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='appointments')",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }
}

#[test]
fn appointment_schema_is_lazy_and_retries_after_failure() -> anyhow::Result<()> {
    let store = Store::in_memory()?;
    assert!(!store.has_appointment_table());
    store.conn().execute_batch("PRAGMA query_only = ON")?;
    assert!(store.active_appointments().is_err());
    assert!(!store.has_appointment_table());
    store.conn().execute_batch("PRAGMA query_only = OFF")?;
    assert!(store.active_appointments()?.is_empty());
    assert!(store.has_appointment_table());
    // A second list must not try to recreate the index.
    store
        .conn()
        .execute_batch("DROP INDEX appointment_pending")?;
    assert!(store.active_appointments()?.is_empty());
    assert!(
        !store
            .conn()
            .prepare("SELECT 1 FROM sqlite_master WHERE name='appointment_pending'")?
            .exists([])?
    );
    Ok(())
}
