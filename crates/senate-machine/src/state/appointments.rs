//! Control-plane journal. Only the daemon's appointment writer opens this table.
//! The answer and the pre-apply history cursor are one durable write.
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

/// A removal may end an appointment without changing the last event ID.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct Expected {
    pub last: Option<EventId>,
    pub ended: bool,
    pub chair: Option<SenatorName>,
    pub managed: Vec<CommitteeId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Record {
    pub card: AppointmentCard,
    pub requester: Identity,
    pub owner: String,
    pub term: String,
    pub before: Option<Expected>,
    pub approving_session: Option<Identity>,
}

impl Store {
    pub(crate) fn appointment_records(
        &self,
        id: Option<&EventId>,
        since: i64,
    ) -> Result<Vec<Record>, IpcError> {
        let conn = self.conn();
        conn.execute_batch("CREATE TABLE IF NOT EXISTS appointments(
            id TEXT PRIMARY KEY, pending INTEGER NOT NULL, refused_at INTEGER, record TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS appointment_pending ON appointments(pending,refused_at);").map_err(IpcError::internal)?;
        let mut query = conn
            .prepare(
                "SELECT record FROM appointments WHERE
            CASE WHEN ?1 IS NULL THEN pending OR refused_at>=?2 ELSE id=?1 END ORDER BY id",
            )
            .map_err(IpcError::internal)?;
        let rows = query
            .query_map(params![id.map(ToString::to_string), since], |r| {
                r.get::<_, String>(0)
            })
            .map_err(IpcError::internal)?;
        rows.map(|row| {
            serde_json::from_str(&row.map_err(IpcError::internal)?).map_err(IpcError::internal)
        })
        .collect()
    }

    pub(crate) fn save_appointment(&self, record: &Record) -> Result<(), IpcError> {
        let card = &record.card;
        let refused = card.state == AppointmentState::Refused;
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
