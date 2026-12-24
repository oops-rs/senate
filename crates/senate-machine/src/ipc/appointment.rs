//! A private Speaker card has no committee thread or ordinary desk-worker actions.
use super::*;

pub const APPOINTMENTS_OFF: &str = "appointments_off";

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
    /// A secretary names the chair of a committee it manages. Reuse `id` to
    /// retry: it returns what the first call did and appoints nobody again.
    Chair {
        id: EventId,
        committee: CommitteeId,
        senator: SenatorName,
    },
    Desk {
        decision: AppointmentDecision,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AppointmentDecision {
    Overview,
    ReviewRules,
    List,
    ReviewRemoval {
        senator: SenatorName,
        committee: Option<CommitteeId>,
    },
    /// The Speaker's own wish: `senator` manages these committees too. The
    /// card asks the question; nothing is granted until it is approved.
    ReviewAddition {
        senator: SenatorName,
        committees: Vec<CommitteeId>,
    },
    Show {
        id: EventId,
    },
    Approve {
        id: EventId,
    },
    Refuse {
        id: EventId,
    },
    AllowRetry {
        id: EventId,
    },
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
    /// A removal is a Speaker action. Session requests only add.
    #[serde(default)]
    pub removal: bool,
    #[serde(default)]
    pub retained: Vec<CommitteeId>,
    #[serde(default)]
    pub completed: Vec<CommitteeId>,
    #[serde(default)]
    pub pending: Vec<CommitteeId>,
    pub reason: Option<String>,
    /// Plain text. Never concatenate a note into this prompt.
    pub question: String,
    /// Separate from the original question when a chair change supersedes it.
    pub chair_now: Option<String>,
    pub quoted_alias: Option<String>,
    pub quoted_note: Option<String>,
    pub recent_refusal: bool,
    pub expires_at: DateTime<Utc>,
    pub state: AppointmentState,
    pub decided_by: Option<AppointmentActor>,
    pub decided_at: Option<DateTime<Utc>>,
    pub retry_allowed_by: Option<AppointmentActor>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AppointmentOverview {
    pub key: String,
    pub machine: String,
    pub local: bool,
    pub presence_required: bool,
    pub enabled: bool,
    pub pending: bool,
    pub scopes: Vec<AppointmentScope>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct AppointmentScope {
    pub senator: SenatorName,
    pub committees: Vec<CommitteeId>,
    pub pending: Vec<CommitteeId>,
}

impl Request {
    pub(crate) fn appointment_decision_id(&self) -> Option<&EventId> {
        use AppointmentAction::Desk;
        use AppointmentDecision::*;
        let decision = match self {
            Self::AppointmentDesk { decision }
            | Self::Appointment {
                action: Desk { decision },
                ..
            }
            | Self::AppointmentRelay {
                action: Desk { decision },
                ..
            } => decision,
            _ => return None,
        };
        match decision {
            Approve { id } | Refuse { id } | AllowRetry { id } => Some(id),
            Overview
            | ReviewRules
            | List
            | Show { .. }
            | ReviewRemoval { .. }
            | ReviewAddition { .. } => None,
        }
    }

    /// Once a decision could have reached the writer, only a lookup
    /// can tell the caller whether it won.
    pub(crate) fn appointment_unknown(&self) -> Option<IpcError> {
        let id = self.appointment_decision_id()?;
        Some(IpcError::new(
            codes::APPOINTMENT_UNKNOWN,
            format!(
                "The decision may have been recorded. Check with `senate appointment show {id}`. / 答复可能已记录。请运行 `senate appointment show {id}` 核对。"
            ),
        ))
    }

    pub fn appointment_transport_error(&self, error: ClientError) -> ClientError {
        if matches!(error, ClientError::Remote(_)) {
            return error;
        }
        self.appointment_unknown()
            .map_or(error, ClientError::Remote)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_uncertain_writes_need_a_decision_lookup() {
        let id = EventId::new();
        for decision in [
            AppointmentDecision::Approve { id: id.clone() },
            AppointmentDecision::Refuse { id: id.clone() },
            AppointmentDecision::AllowRetry { id: id.clone() },
        ] {
            for req in [
                Request::AppointmentDesk {
                    decision: decision.clone(),
                },
                Request::Appointment {
                    session: SessionSelector::default(),
                    action: AppointmentAction::Desk {
                        decision: decision.clone(),
                    },
                },
                Request::AppointmentRelay {
                    session_id: "run".into(),
                    incarnation: 7,
                    action: AppointmentAction::Desk { decision },
                },
            ] {
                let err = req.appointment_transport_error(ClientError::Timeout);
                assert!(
                    err.to_string()
                        .contains(&format!("senate appointment show {id}"))
                );
                let refused = ClientError::Remote(IpcError::bad_request("blocked"));
                assert!(
                    matches!(req.appointment_transport_error(refused),ClientError::Remote(e) if e.message=="blocked")
                );
            }
        }
        let read = Request::AppointmentDesk {
            decision: AppointmentDecision::Show { id },
        };
        assert!(matches!(
            read.appointment_transport_error(ClientError::Timeout),
            ClientError::Timeout
        ));
    }
}
