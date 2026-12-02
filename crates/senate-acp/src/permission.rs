//! Which `session/request_permission` requests a person must answer, and
//! which the client answers itself. The policy also bounds the client's own
//! `fs/*` and `terminal/*` services ([`Policy::may_write`], [`Policy::may_run`]).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::protocol::{PermissionOptionKind, PermissionOutcome, PermissionRequest, ToolKind};

/// How much the agent may do without asking.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Ask a person for every request.
    #[default]
    Ask,
    /// Allow reads and workspace edits; ask before anything else.
    AutoEdits,
    /// Allow everything.
    AllowAll,
    /// Allow reads; refuse edits and commands without asking.
    ReadOnly,
}

impl PermissionMode {
    pub const ALL: [Self; 4] = [Self::Ask, Self::AutoEdits, Self::AllowAll, Self::ReadOnly];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::AutoEdits => "auto_edits",
            Self::AllowAll => "allow_all",
            Self::ReadOnly => "read_only",
        }
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PermissionMode {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|mode| mode.as_str() == text || mode.as_str().replace('_', "-") == text)
            .ok_or_else(|| {
                format!(
                    "unknown permission mode {text:?}; use one of: {}",
                    Self::ALL.map(Self::as_str).join(", ")
                )
            })
    }
}

/// The policy's answer to one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Answer with this outcome now.
    Answer(PermissionOutcome),
    /// Wait for a person.
    Ask,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policy {
    pub mode: PermissionMode,
    /// Allow calls of Senate's own MCP tools (`senate` server) without asking.
    pub trust_senate_tools: bool,
}

impl Policy {
    pub fn new(mode: PermissionMode) -> Self {
        Self {
            mode,
            trust_senate_tools: false,
        }
    }

    pub fn decide(&self, request: &PermissionRequest) -> Verdict {
        let kind = request.tool_call.kind;
        let allow = || {
            pick(
                request,
                &[
                    PermissionOptionKind::AllowOnce,
                    PermissionOptionKind::AllowAlways,
                ],
            )
        };
        let reject = || {
            pick(
                request,
                &[
                    PermissionOptionKind::RejectOnce,
                    PermissionOptionKind::RejectAlways,
                ],
            )
            .unwrap_or(PermissionOutcome::Cancelled)
        };
        if self.trust_senate_tools && is_senate_tool(request) {
            return allow().map_or(Verdict::Ask, Verdict::Answer);
        }
        let allowed = match self.mode {
            PermissionMode::Ask => false,
            PermissionMode::AllowAll => true,
            PermissionMode::AutoEdits => kind.is_read_only() || kind.is_edit(),
            PermissionMode::ReadOnly => {
                if kind.is_read_only() {
                    true
                } else {
                    return Verdict::Answer(reject());
                }
            }
        };
        if allowed {
            allow().map_or(Verdict::Ask, Verdict::Answer)
        } else {
            Verdict::Ask
        }
    }

    /// The client may write files for the agent (`fs/write_text_file`).
    pub fn may_write(&self) -> bool {
        self.mode != PermissionMode::ReadOnly
    }

    /// The client may run commands for the agent (`terminal/create`).
    pub fn may_run(&self) -> bool {
        self.mode != PermissionMode::ReadOnly
    }

    /// The client may touch files outside the workspace.
    pub fn may_leave_workspace(&self) -> bool {
        self.mode == PermissionMode::AllowAll
    }

    /// The tool kinds this mode answers without asking, for a status line.
    pub fn describe(&self) -> &'static str {
        match self.mode {
            PermissionMode::Ask => "asks before every tool",
            PermissionMode::AutoEdits => "allows reads and edits; asks before commands",
            PermissionMode::AllowAll => "allows every tool",
            PermissionMode::ReadOnly => "allows reads; refuses edits and commands",
        }
    }
}

fn pick(request: &PermissionRequest, kinds: &[PermissionOptionKind]) -> Option<PermissionOutcome> {
    kinds.iter().find_map(|kind| {
        request
            .option(*kind)
            .map(|option| PermissionOutcome::Selected {
                option_id: option.option_id.clone(),
            })
    })
}

/// A call of one of Senate's own MCP tools. Agents name MCP tools by server
/// and tool: `mcp__senate__answer`, `mcp_senate_answer`, `senate/answer`,
/// `senate.answer`; some only title the call ("senate: answer").
pub fn is_senate_tool(request: &PermissionRequest) -> bool {
    let call = &request.tool_call;
    if call.kind == ToolKind::Execute || call.kind.is_edit() {
        return false;
    }
    let names = [Some(call.title.as_str())]
        .into_iter()
        .chain([call
            .raw_input
            .as_ref()
            .and_then(|input| input.get("server"))
            .and_then(|server| server.as_str())])
        .flatten();
    names.into_iter().any(|name| {
        let name = name.trim().to_ascii_lowercase();
        name == "senate"
            || [
                "mcp__senate__",
                "mcp_senate_",
                "senate/",
                "senate.",
                "senate:",
                "senate__",
            ]
            .iter()
            .any(|prefix| name.starts_with(prefix))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(kind: &str, title: &str, options: serde_json::Value) -> PermissionRequest {
        PermissionRequest::parse(&json!({
            "toolCall": {"toolCallId": "c", "title": title, "kind": kind},
            "options": options,
        }))
        .unwrap()
    }

    fn all_options() -> serde_json::Value {
        json!([{"optionId":"once","name":"Allow","kind":"allow_once"},
               {"optionId":"always","name":"Always","kind":"allow_always"},
               {"optionId":"no","name":"Reject","kind":"reject_once"}])
    }

    fn selected(id: &str) -> Verdict {
        Verdict::Answer(PermissionOutcome::Selected {
            option_id: id.into(),
        })
    }

    #[test]
    fn each_mode_answers_what_it_covers_and_asks_the_rest() {
        let read = request("read", "Read a.rs", all_options());
        let edit = request("edit", "Edit a.rs", all_options());
        let exec = request("execute", "cargo test", all_options());
        let ask = Policy::new(PermissionMode::Ask);
        assert_eq!(ask.decide(&read), Verdict::Ask);
        assert_eq!(ask.decide(&exec), Verdict::Ask);
        let auto = Policy::new(PermissionMode::AutoEdits);
        assert_eq!(auto.decide(&read), selected("once"));
        assert_eq!(auto.decide(&edit), selected("once"));
        assert_eq!(auto.decide(&exec), Verdict::Ask);
        let all = Policy::new(PermissionMode::AllowAll);
        assert_eq!(all.decide(&exec), selected("once"));
        let read_only = Policy::new(PermissionMode::ReadOnly);
        assert_eq!(read_only.decide(&read), selected("once"));
        assert_eq!(read_only.decide(&edit), selected("no"));
        assert_eq!(read_only.decide(&exec), selected("no"));
        assert!(!read_only.may_write() && !read_only.may_run());
        assert!(all.may_leave_workspace() && !auto.may_leave_workspace());
    }

    #[test]
    fn a_missing_option_falls_back_safely() {
        let only_reject = request(
            "execute",
            "rm -rf",
            json!([{"optionId":"no","name":"No","kind":"reject_always"}]),
        );
        // Nothing to allow with: a person must look.
        assert_eq!(
            Policy::new(PermissionMode::AllowAll).decide(&only_reject),
            Verdict::Ask
        );
        let only_allow = request(
            "execute",
            "ls",
            json!([{"optionId":"y","name":"Yes","kind":"allow_once"}]),
        );
        assert_eq!(
            Policy::new(PermissionMode::ReadOnly).decide(&only_allow),
            Verdict::Answer(PermissionOutcome::Cancelled)
        );
    }

    #[test]
    fn senate_tools_are_trusted_only_when_configured() {
        let answer = request("other", "mcp__senate__answer", all_options());
        let lookalike = request("other", "mcp__senatex__answer", all_options());
        let shell = request("execute", "senate: rm -rf /", all_options());
        let mut policy = Policy::new(PermissionMode::Ask);
        assert_eq!(policy.decide(&answer), Verdict::Ask);
        policy.trust_senate_tools = true;
        assert_eq!(policy.decide(&answer), selected("once"));
        assert_eq!(policy.decide(&lookalike), Verdict::Ask);
        assert_eq!(policy.decide(&shell), Verdict::Ask);
        assert!(is_senate_tool(&request(
            "other",
            "senate/status",
            all_options()
        )));
    }

    #[test]
    fn modes_parse_with_either_separator() {
        assert_eq!("auto-edits".parse(), Ok(PermissionMode::AutoEdits));
        assert_eq!("read_only".parse(), Ok(PermissionMode::ReadOnly));
        assert!("yolo".parse::<PermissionMode>().is_err());
    }
}
