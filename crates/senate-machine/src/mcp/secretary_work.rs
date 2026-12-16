use rmcp::schemars::JsonSchema;
use senate_core::secretary_work::{
    IntelligentTaskGrant, IntelligentTaskKind, IntelligentTaskSubmission, SecretaryWorkOp,
    SecretaryWorkUpdate, WorkThread,
};
use senate_core::{CommitteeId, EventId, Seq, Step};
use serde::Deserialize;

use super::{Request, SessionSelector, StepParam, parse_senator};

pub(super) const HELP: &str = "Read or record work shared by this session's secretary team, or claim and submit delegated Senate intelligent tasks. Actions are members, list, read, create, claim, assign, progress, note, handoff, list_tasks, claim_task, submit_task and fail_task. Use principal when this session belongs to several teams. For delegated tasks, use list_tasks (optional committee, task_kind, include_closed), claim_task (item, optional lease_secs), submit_task (item, attempt, submission JSON), or fail_task (item, attempt, text).";

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct SecretaryWorkParams {
    pub action: String,
    pub principal: Option<String>,
    pub item: Option<String>,
    /// An operation ID to reuse when retrying the same change.
    pub id: Option<String>,
    pub title: Option<String>,
    pub committee: Option<String>,
    pub thread: Option<u64>,
    pub state: Option<String>,
    pub steps: Option<Vec<StepParam>>,
    pub text: Option<String>,
    pub to: Option<String>,
    pub offset: Option<usize>,
    pub after: Option<String>,
    pub task_kind: Option<String>,
    pub include_closed: Option<bool>,
    pub lease_secs: Option<u64>,
    pub attempt: Option<u32>,
    #[schemars(with = "Option<serde_json::Value>")]
    pub submission: Option<serde_json::Value>,
    #[schemars(with = "Option<serde_json::Value>")]
    pub grant: Option<serde_json::Value>,
}

fn parse_id(raw: &str) -> Result<EventId, String> {
    raw.parse::<EventId>().map_err(|e| e.to_string())
}

fn parse_task_kind(raw: &str) -> Result<IntelligentTaskKind, String> {
    serde_json::from_value(serde_json::Value::String(raw.to_owned())).map_err(|_| {
        "task_kind is semantic_triage, route_selection, memory_digest, brief_top, agreement_check or offline_cover"
            .into()
    })
}

impl SecretaryWorkParams {
    pub(super) fn request(self, session: SessionSelector) -> Result<Request, String> {
        if session.session_id.is_none() && session.claude_pid.is_none() {
            return Err("secretary work requires a registered coding session".into());
        }
        let principal = self.principal.as_deref().map(parse_senator).transpose()?;
        let item = || parse_id(self.item.as_deref().ok_or("name the work item")?);
        let id = || {
            Ok::<_, String>(
                self.id
                    .as_deref()
                    .map(parse_id)
                    .transpose()?
                    .unwrap_or_default(),
            )
        };
        let operation = match self.action.as_str() {
            "members" => SecretaryWorkOp::Members,
            "list" => SecretaryWorkOp::List {
                after: self.after.as_deref().map(parse_id).transpose()?,
            },
            "read" => SecretaryWorkOp::Read {
                item: item()?,
                offset: self.offset.unwrap_or_default(),
            },
            "create" => {
                let thread = match (self.committee, self.thread) {
                    (Some(committee), Some(root)) => Some(WorkThread {
                        committee: CommitteeId::new(committee).map_err(|e| e.to_string())?,
                        root: Seq(root),
                    }),
                    (None, None) => None,
                    _ => return Err("name both the committee and the source thread".into()),
                };
                SecretaryWorkOp::Create {
                    id: id()?,
                    title: self.title.ok_or("provide a title")?,
                    thread,
                }
            }
            "list_tasks" => SecretaryWorkOp::ListIntelligentTasks {
                committee: self
                    .committee
                    .map(CommitteeId::new)
                    .transpose()
                    .map_err(|e| e.to_string())?,
                kind: self.task_kind.as_deref().map(parse_task_kind).transpose()?,
                include_closed: self.include_closed.unwrap_or(false),
            },
            "claim_task" => SecretaryWorkOp::ClaimIntelligentTask {
                task: item()?,
                id: id()?,
                lease_secs: self.lease_secs,
            },
            "submit_task" => {
                let raw = self.submission.ok_or("provide submission JSON")?;
                let submission: IntelligentTaskSubmission = serde_json::from_value(raw)
                    .map_err(|e| format!("invalid submission payload: {e}"))?;
                SecretaryWorkOp::SubmitIntelligentTask {
                    task: item()?,
                    id: id()?,
                    attempt: self.attempt.ok_or("provide the claimed attempt number")?,
                    submission,
                }
            }
            "fail_task" => SecretaryWorkOp::FailIntelligentTask {
                task: item()?,
                id: id()?,
                attempt: self.attempt.ok_or("provide the claimed attempt number")?,
                error: self.text.ok_or("provide the failure reason in text")?,
            },
            "grant_task" => {
                let worker = parse_senator(self.to.as_deref().ok_or("name the worker in to")?)?;
                let grant = self
                    .grant
                    .map(serde_json::from_value::<IntelligentTaskGrant>)
                    .transpose()
                    .map_err(|e| format!("invalid grant payload: {e}"))?;
                SecretaryWorkOp::SetIntelligentGrant { worker, grant }
            }
            action => {
                let update = match action {
                    "claim" => SecretaryWorkUpdate::Claim,
                    "assign" => SecretaryWorkUpdate::Assign {
                        to: parse_senator(self.to.as_deref().ok_or("name the assignee")?)?,
                    },
                    "progress" => SecretaryWorkUpdate::Progress {
                        state: serde_json::from_value(serde_json::Value::String(
                            self.state.ok_or("provide the state")?,
                        ))
                        .map_err(|_| "state is processing, active, suspended or archived")?,
                        steps: self.steps.map(|steps| {
                            steps
                                .into_iter()
                                .map(|step| Step {
                                    id: step.id,
                                    label: step.label,
                                    done: step.done,
                                })
                                .collect()
                        }),
                    },
                    "note" => SecretaryWorkUpdate::Note {
                        text: self.text.ok_or("provide the note text")?,
                    },
                    "handoff" => SecretaryWorkUpdate::Handoff {
                        to: self.to.as_deref().map(parse_senator).transpose()?,
                        text: self.text.ok_or("provide the handoff note")?,
                    },
                    _ => return Err(
                        "action is members, list, read, create, claim, assign, progress, note, handoff, list_tasks, claim_task, submit_task or fail_task"
                            .into(),
                    ),
                };
                SecretaryWorkOp::Change {
                    item: item()?,
                    id: id()?,
                    update,
                }
            }
        };
        Ok(Request::SecretaryWork {
            session,
            principal,
            operation,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_needs_a_session_and_links_the_qualified_source_thread() {
        let params = || -> SecretaryWorkParams {
            serde_json::from_value(serde_json::json!({
                "action": "create", "title": "Review queue", "committee": "delivery", "thread": 1
            }))
            .unwrap()
        };
        assert!(params().request(SessionSelector::default()).is_err());
        let session = SessionSelector {
            session_id: Some("native-session".into()),
            claude_pid: None,
        };
        let request = params().request(session.clone()).unwrap();
        let Request::SecretaryWork {
            session: selected,
            operation:
                SecretaryWorkOp::Create {
                    thread: Some(source),
                    ..
                },
            ..
        } = request
        else {
            panic!("{request:?}")
        };
        assert_eq!(selected, session);
        assert_eq!(source.committee.as_str(), "delivery");
        assert_eq!(source.root, Seq(1));
    }

    #[test]
    fn intelligent_task_actions_parse_into_typed_operations() {
        let session = SessionSelector {
            session_id: Some("sec-session".into()),
            claude_pid: None,
        };
        let task_id = EventId::new();
        let params: SecretaryWorkParams = serde_json::from_value(serde_json::json!({
            "action": "submit_task",
            "item": task_id,
            "attempt": 2,
            "submission": {
                "kind": "brief_top",
                "text": "1. Ship decoupled triage\n2. Verify memory fold"
            }
        }))
        .unwrap();
        let request = params.request(session).unwrap();
        assert!(matches!(
            request,
            Request::SecretaryWork {
                operation: SecretaryWorkOp::SubmitIntelligentTask {
                    task,
                    attempt: 2,
                    submission: IntelligentTaskSubmission::BriefTop { .. },
                    ..
                },
                ..
            } if task == task_id
        ));
    }
}
