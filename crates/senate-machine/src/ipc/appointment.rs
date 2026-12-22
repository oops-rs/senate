//! A private Speaker card has no committee thread or ordinary desk-worker actions.
use super::*;

/// No product writers or discovery until scoped appointments are available.
pub const APPOINTMENTS_ENABLED: bool = false;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppointmentRole {
    Secretary,
    Chair,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum AppointmentAction {
    Request {
        role: AppointmentRole,
        committees: Vec<CommitteeId>,
        note: Option<String>,
    },
    Status {
        id: EventId,
    },
    Desk {
        decision: AppointmentDecision,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AppointmentDecision {
    List,
    Show { id: EventId },
    Approve { id: EventId },
    Refuse { id: EventId },
    AllowRetry { id: EventId },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppointmentState {
    Open,
    Approved,
    Applied,
    Refused,
    Expired,
    SessionEnded,
    Superseded,
    GrantRefused,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AppointmentActor {
    Person {
        speaker: SenatorName,
        /// Authenticated answering machine or paired device. Older records
        /// have no attribution and must not be assigned to the local machine.
        #[serde(default)]
        machine: Option<String>,
        presence_checked: bool,
    },
    Session {
        speaker: SenatorName,
        session_id: String,
        machine: String,
        incarnation: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppointmentCard {
    pub id: EventId,
    pub senator: SenatorName,
    pub session_id: String,
    pub machine: String,
    pub role: AppointmentRole,
    pub committees: Vec<CommitteeId>,
    /// Plain text. Never concatenate a note into this prompt.
    pub question: String,
    pub quoted_alias: Option<String>,
    pub quoted_note: Option<String>,
    pub recent_refusal: bool,
    pub expires_at: DateTime<Utc>,
    pub state: AppointmentState,
    pub decided_by: Option<AppointmentActor>,
    pub decided_at: Option<DateTime<Utc>>,
    pub retry_allowed_by: Option<AppointmentActor>,
}
