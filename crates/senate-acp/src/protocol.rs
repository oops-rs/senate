//! The typed surface of an ACP v1 session: what the agent tells the client
//! ([`AcpEvent`]) and what a front end asks of it ([`AcpCommand`]).
//!
//! Wire shapes follow <https://agentclientprotocol.com> (protocol version 1).
//! Fields this client does not interpret stay available as raw JSON.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::oneshot;

/// The ACP protocol version this client speaks.
pub const PROTOCOL_VERSION: u64 = 1;

/// What the agent advertised in `initialize` and `session/new|load`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// The agent's own session ID (`session/new`), stable across `session/load`.
    pub session_id: String,
    /// The session was resumed with `session/load`.
    pub loaded: bool,
    /// `agentCapabilities.loadSession`.
    pub load_session: bool,
    /// `agentInfo.name` / `agentInfo.title`, when given.
    pub agent_name: Option<String>,
    pub agent_version: Option<String>,
    pub modes: Option<Modes>,
    pub config_options: Vec<ConfigOption>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Modes {
    pub current_mode_id: String,
    #[serde(default)]
    pub available_modes: Vec<Mode>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mode {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A session configuration option (`configOptions`): a model or a reasoning
/// level, say. Only `select` options have choices this client can offer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigOption {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub current_value: Value,
    /// Flat choices, or groups with their own `options`.
    #[serde(default)]
    pub options: Vec<Value>,
}

impl ConfigOption {
    /// `(value, name)` of every choice, groups flattened.
    pub fn choices(&self) -> Vec<(String, String)> {
        fn walk(options: &[Value], out: &mut Vec<(String, String)>) {
            for option in options {
                if let Some(group) = option.get("options").and_then(Value::as_array) {
                    walk(group, out);
                } else if let Some(value) = option.get("value").and_then(Value::as_str) {
                    let name = option.get("name").and_then(Value::as_str).unwrap_or(value);
                    out.push((value.to_owned(), name.to_owned()));
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.options, &mut out);
        out
    }

    pub fn current(&self) -> Option<&str> {
        self.current_value.as_str()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AvailableCommand {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// `input.hint`: what to type after the command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    #[serde(other)]
    Other,
}

impl ToolKind {
    /// Reading, searching, thinking or fetching: nothing on this machine changes.
    pub fn is_read_only(self) -> bool {
        matches!(self, Self::Read | Self::Search | Self::Think | Self::Fetch)
    }

    /// Changes files in the workspace.
    pub fn is_edit(self) -> bool {
        matches!(self, Self::Edit | Self::Delete | Self::Move)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

/// One piece of a tool call's output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ToolContent {
    Text(String),
    Diff {
        path: String,
        old_text: Option<String>,
        new_text: String,
    },
    Terminal(String),
}

impl ToolContent {
    fn parse(value: &Value) -> Option<Self> {
        match value.get("type")?.as_str()? {
            "content" => content_text(value.get("content")?).map(Self::Text),
            "diff" => Some(Self::Diff {
                path: value.get("path")?.as_str()?.to_owned(),
                old_text: value
                    .get("oldText")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                new_text: value.get("newText")?.as_str()?.to_owned(),
            }),
            "terminal" => Some(Self::Terminal(
                value.get("terminalId")?.as_str()?.to_owned(),
            )),
            _ => None,
        }
    }
}

/// A tool call as last reported: `tool_call`, then `tool_call_update`s
/// folded in with [`ToolCall::apply`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub title: String,
    pub kind: ToolKind,
    pub status: ToolStatus,
    pub content: Vec<ToolContent>,
    /// `(path, line)` of the files it touches.
    pub locations: Vec<(String, Option<u64>)>,
    pub raw_input: Option<Value>,
    pub raw_output: Option<Value>,
}

impl ToolCall {
    /// A `tool_call` update, or the `toolCall` of a permission request.
    pub fn parse(value: &Value) -> Option<Self> {
        let id = value.get("toolCallId")?.as_str()?.to_owned();
        let mut call = Self {
            id,
            title: String::new(),
            kind: ToolKind::Other,
            status: ToolStatus::Pending,
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
        };
        call.apply(value);
        Some(call)
    }

    /// Fold in the fields a `tool_call_update` sets; absent ones stay.
    pub fn apply(&mut self, update: &Value) {
        if let Some(title) = update.get("title").and_then(Value::as_str) {
            self.title = title.to_owned();
        }
        if let Some(kind) = update.get("kind")
            && let Ok(kind) = serde_json::from_value(kind.clone())
        {
            self.kind = kind;
        }
        if let Some(status) = update.get("status")
            && let Ok(status) = serde_json::from_value(status.clone())
        {
            self.status = status;
        }
        if let Some(content) = update.get("content").and_then(Value::as_array) {
            self.content = content.iter().filter_map(ToolContent::parse).collect();
        }
        if let Some(locations) = update.get("locations").and_then(Value::as_array) {
            self.locations = locations
                .iter()
                .filter_map(|location| {
                    Some((
                        location.get("path")?.as_str()?.to_owned(),
                        location.get("line").and_then(Value::as_u64),
                    ))
                })
                .collect();
        }
        if let Some(input) = update.get("rawInput").filter(|v| !v.is_null()) {
            self.raw_input = Some(input.clone());
        }
        if let Some(output) = update.get("rawOutput").filter(|v| !v.is_null()) {
            self.raw_output = Some(output.clone());
        }
    }

    /// The title, else the kind: a label that is never empty.
    pub fn label(&self) -> String {
        if self.title.trim().is_empty() {
            format!("{:?}", self.kind).to_lowercase()
        } else {
            self.title.clone()
        }
    }

    /// The text of its `content` blocks.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|content| match content {
                ToolContent::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanEntry {
    pub content: String,
    #[serde(default)]
    pub priority: String,
    /// `pending`, `in_progress` or `completed`.
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

impl PermissionOptionKind {
    pub fn allows(self) -> bool {
        matches!(self, Self::AllowOnce | Self::AllowAlways)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: PermissionOptionKind,
}

/// `session/request_permission`: the agent waits for one of `options`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub tool_call: ToolCall,
    pub options: Vec<PermissionOption>,
}

impl PermissionRequest {
    pub fn parse(params: &Value) -> Option<Self> {
        let mut tool_call = ToolCall::parse(params.get("toolCall")?)?;
        if tool_call.title.is_empty()
            && let Some(name) = params["toolCall"].get("name").and_then(Value::as_str)
        {
            // Some agents name the tool instead of titling the call.
            tool_call.title = name.to_owned();
        }
        let options = params
            .get("options")?
            .as_array()?
            .iter()
            .filter_map(|option| serde_json::from_value(option.clone()).ok())
            .collect::<Vec<PermissionOption>>();
        (!options.is_empty()).then_some(Self { tool_call, options })
    }

    /// The first option of `kind`.
    pub fn option(&self, kind: PermissionOptionKind) -> Option<&PermissionOption> {
        self.options.iter().find(|option| option.kind == kind)
    }

    /// One line for a list or a log: the tool's title.
    pub fn summary(&self) -> String {
        self.tool_call.label()
    }
}

/// The answer to a permission request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PermissionOutcome {
    Selected {
        #[serde(rename = "optionId")]
        option_id: String,
    },
    Cancelled,
}

/// Who settled a permission request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum Resolver {
    /// The permission policy, without asking anyone.
    Policy,
    /// A front end attached to this process (the terminal).
    Local,
    /// Someone elsewhere (`senate session approve`, the app).
    Remote { actor: Option<String> },
    /// The turn was cancelled while it waited.
    TurnCancelled,
}

/// Where a prompt came from, for a front end to label it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptOrigin {
    /// Typed by the person at this client.
    Person,
    /// Delivered by Senate (a committee message).
    Senate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
    #[serde(other)]
    Other,
}

/// Everything a front end shows, in the order the agent said it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AcpEvent {
    /// `session/load` began: updates until [`AcpEvent::Ready`] replay history.
    Replaying,
    /// The session is open and takes prompts.
    Ready(SessionInfo),
    UserMessage {
        text: String,
    },
    AgentMessage {
        text: String,
    },
    Thought {
        text: String,
    },
    ToolCall(ToolCall),
    /// The call as it now stands, with the update folded in.
    ToolCallUpdate(ToolCall),
    Plan {
        entries: Vec<PlanEntry>,
    },
    Commands {
        commands: Vec<AvailableCommand>,
    },
    ModeChanged {
        mode_id: String,
    },
    ConfigOptions {
        options: Vec<ConfigOption>,
    },
    TurnStarted {
        turn: u64,
        origin: PromptOrigin,
        text: String,
    },
    TurnEnded {
        turn: u64,
        stop_reason: Option<StopReason>,
        error: Option<String>,
    },
    /// The policy asks a person: answer with [`AcpCommand::ResolvePermission`].
    PermissionRequested {
        id: u64,
        request: PermissionRequest,
    },
    PermissionResolved {
        id: u64,
        request: PermissionRequest,
        outcome: PermissionOutcome,
        resolver: Resolver,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
    /// The connection ended; nothing follows.
    Closed {
        error: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

/// Why a prompt was not started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptRefused {
    /// A turn is already running.
    Busy,
    /// The session is not open, or the connection ended.
    Closed,
}

/// What a front end asks of the session.
#[derive(Debug)]
pub enum AcpCommand {
    /// Start a turn. The reply is the turn number, or why none started.
    Prompt {
        text: String,
        origin: PromptOrigin,
        reply: Option<oneshot::Sender<Result<u64, PromptRefused>>>,
    },
    /// `session/cancel` the running turn.
    Cancel,
    SetMode {
        mode_id: String,
    },
    SetConfigOption {
        config_id: String,
        value: String,
    },
    /// Answer permission request `id`. The reply says whether it was still
    /// waiting (an answer from elsewhere may have settled it first).
    ResolvePermission {
        id: u64,
        outcome: PermissionOutcome,
        resolver: Resolver,
        reply: Option<oneshot::Sender<bool>>,
    },
    /// Close the connection and stop the agent.
    Shutdown,
}

/// The text of a content block, when it is text (or a text resource).
pub fn content_text(block: &Value) -> Option<String> {
    match block.get("type")?.as_str()? {
        "text" => block.get("text")?.as_str().map(str::to_owned),
        "resource" => block
            .get("resource")?
            .get("text")?
            .as_str()
            .map(str::to_owned),
        "resource_link" => block
            .get("uri")
            .and_then(Value::as_str)
            .map(|uri| format!("[{uri}]")),
        _ => None,
    }
}

/// The event a `session/update` notification's `update` carries, given the
/// tool calls seen so far (updated in place).
pub fn parse_update(
    update: &Value,
    calls: &mut std::collections::HashMap<String, ToolCall>,
) -> Option<AcpEvent> {
    let text = || content_text(update.get("content")?);
    Some(match update.get("sessionUpdate")?.as_str()? {
        "user_message_chunk" => AcpEvent::UserMessage { text: text()? },
        "agent_message_chunk" => AcpEvent::AgentMessage { text: text()? },
        "agent_thought_chunk" => AcpEvent::Thought { text: text()? },
        "tool_call" => {
            let call = ToolCall::parse(update)?;
            calls.insert(call.id.clone(), call.clone());
            AcpEvent::ToolCall(call)
        }
        "tool_call_update" => {
            let id = update.get("toolCallId")?.as_str()?;
            let call = match calls.get_mut(id) {
                Some(call) => {
                    call.apply(update);
                    call.clone()
                }
                None => {
                    let call = ToolCall::parse(update)?;
                    calls.insert(call.id.clone(), call.clone());
                    call
                }
            };
            if matches!(call.status, ToolStatus::Completed | ToolStatus::Failed) {
                calls.remove(id);
            }
            AcpEvent::ToolCallUpdate(call)
        }
        "plan" => AcpEvent::Plan {
            entries: update
                .get("entries")?
                .as_array()?
                .iter()
                .filter_map(|entry| serde_json::from_value(entry.clone()).ok())
                .collect(),
        },
        "available_commands_update" => AcpEvent::Commands {
            commands: update
                .get("availableCommands")?
                .as_array()?
                .iter()
                .filter_map(|command| {
                    Some(AvailableCommand {
                        name: command.get("name")?.as_str()?.to_owned(),
                        description: command
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        hint: command
                            .pointer("/input/hint")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                    })
                })
                .collect(),
        },
        "current_mode_update" => AcpEvent::ModeChanged {
            mode_id: update.get("currentModeId")?.as_str()?.to_owned(),
        },
        "config_option_update" | "config_options_update" => AcpEvent::ConfigOptions {
            options: parse_config_options(update.get("configOptions")?),
        },
        _ => return None,
    })
}

pub fn parse_config_options(value: &Value) -> Vec<ConfigOption> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|option| serde_json::from_value(option.clone()).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn updates_fold_into_one_tool_call_and_forget_it_when_done() {
        let mut calls = HashMap::new();
        let started = parse_update(
            &json!({"sessionUpdate":"tool_call","toolCallId":"t1","title":"Edit a.rs",
                "kind":"edit","status":"pending","locations":[{"path":"/w/a.rs","line":3}]}),
            &mut calls,
        )
        .unwrap();
        let AcpEvent::ToolCall(call) = started else {
            panic!("{started:?}")
        };
        assert_eq!(call.kind, ToolKind::Edit);
        assert_eq!(call.locations, vec![("/w/a.rs".into(), Some(3))]);
        let done = parse_update(
            &json!({"sessionUpdate":"tool_call_update","toolCallId":"t1","status":"completed",
                "content":[{"type":"diff","path":"/w/a.rs","oldText":"a","newText":"b"},
                           {"type":"content","content":{"type":"text","text":"ok"}}]}),
            &mut calls,
        )
        .unwrap();
        let AcpEvent::ToolCallUpdate(call) = done else {
            panic!()
        };
        assert_eq!(call.title, "Edit a.rs");
        assert_eq!(call.status, ToolStatus::Completed);
        assert_eq!(call.text(), "ok");
        assert!(matches!(&call.content[0], ToolContent::Diff { new_text, .. } if new_text == "b"));
        assert!(calls.is_empty());
    }

    #[test]
    fn chunks_commands_modes_and_config_parse() {
        let mut calls = HashMap::new();
        assert_eq!(
            parse_update(
                &json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"hm"}}),
                &mut calls
            ),
            Some(AcpEvent::Thought { text: "hm".into() })
        );
        let Some(AcpEvent::Commands { commands }) = parse_update(
            &json!({"sessionUpdate":"available_commands_update","availableCommands":[
                {"name":"web","description":"Search","input":{"hint":"query"}}]}),
            &mut calls,
        ) else {
            panic!()
        };
        assert_eq!(commands[0].hint.as_deref(), Some("query"));
        let options = parse_config_options(&json!([{"id":"model","name":"Model","type":"select",
            "currentValue":"a","options":[{"value":"a","name":"A"},
            {"group":"g","name":"G","options":[{"value":"b","name":"B"}]}]}]));
        assert_eq!(
            options[0].choices(),
            vec![("a".into(), "A".into()), ("b".into(), "B".into())]
        );
        assert_eq!(options[0].current(), Some("a"));
        assert!(parse_update(&json!({"sessionUpdate":"unknown"}), &mut calls).is_none());
    }

    #[test]
    fn permission_requests_need_options_and_outcomes_match_the_wire() {
        let params = json!({"sessionId":"s","toolCall":{"toolCallId":"c","name":"mcp_senate_answer",
            "kind":"other","rawInput":{"thread":7}},
            "options":[{"optionId":"y","name":"Allow","kind":"allow_once"},
                       {"optionId":"n","name":"Reject","kind":"reject_once"}]});
        let request = PermissionRequest::parse(&params).unwrap();
        assert_eq!(request.summary(), "mcp_senate_answer");
        assert_eq!(
            request
                .option(PermissionOptionKind::RejectOnce)
                .unwrap()
                .option_id,
            "n"
        );
        assert_eq!(
            serde_json::to_value(PermissionOutcome::Selected {
                option_id: "y".into()
            })
            .unwrap(),
            json!({"outcome":"selected","optionId":"y"})
        );
        assert_eq!(
            serde_json::to_value(PermissionOutcome::Cancelled).unwrap(),
            json!({"outcome":"cancelled"})
        );
        let mut empty = params.clone();
        empty["options"] = json!([]);
        assert!(PermissionRequest::parse(&empty).is_none());
    }
}
