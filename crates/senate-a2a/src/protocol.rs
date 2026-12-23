//! The A2A v1.0 wire, as far as a senator needs it: the Agent Card, the
//! JSON-RPC envelope, messages, parts, tasks and the streaming responses.
//!
//! Field names are the specification's JSON names (`camelCase`), enums are
//! written as their v1.0 names (`ROLE_USER`, `TASK_STATE_COMPLETED`). Reading
//! is lenient where it costs nothing: a task state or role in the older
//! lowercase form (`input-required`, `agent`) is understood too, unknown
//! fields are ignored, and a part this crate does not render (a file, raw
//! bytes, structured data) is kept but contributes no text.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

/// The protocol version this crate speaks, sent as [`VERSION_HEADER`].
pub const PROTOCOL_VERSION: &str = "1.0";
/// The header every request names the protocol version in.
pub const VERSION_HEADER: &str = "A2A-Version";
/// Where an agent publishes its card, relative to its base URL.
pub const AGENT_CARD_PATH: &str = ".well-known/agent-card.json";
/// The `protocolBinding` of a JSON-RPC interface.
pub const JSONRPC_BINDING: &str = "JSONRPC";

/// JSON-RPC method names.
pub mod method {
    pub const SEND_MESSAGE: &str = "SendMessage";
    pub const SEND_STREAMING_MESSAGE: &str = "SendStreamingMessage";
    pub const GET_TASK: &str = "GetTask";
    pub const CANCEL_TASK: &str = "CancelTask";
}

/// What an agent says about itself.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCard {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_interfaces: Vec<AgentInterface>,
    /// The single endpoint of a card older than `supportedInterfaces`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// With [`Self::url`]: its transport (`JSONRPC` when absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_transport: Option<String>,
    #[serde(default)]
    pub capabilities: AgentCapabilities,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<AgentSkill>,
}

impl AgentCard {
    /// The URL of the agent's JSON-RPC interface as the card writes it
    /// (possibly relative to the card): the first JSON-RPC entry of
    /// `supportedInterfaces`, else the older single `url` when its transport
    /// is JSON-RPC.
    pub fn jsonrpc_url(&self) -> Option<&str> {
        self.supported_interfaces
            .iter()
            .find(|i| i.protocol_binding.eq_ignore_ascii_case(JSONRPC_BINDING))
            .map(|i| i.url.as_str())
            .or_else(|| {
                self.url.as_deref().filter(|_| {
                    self.preferred_transport
                        .as_deref()
                        .is_none_or(|t| t.eq_ignore_ascii_case(JSONRPC_BINDING))
                })
            })
    }
}

/// One way to reach the agent.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInterface {
    pub url: String,
    /// `JSONRPC`, `GRPC`, `HTTP+JSON`.
    pub protocol_binding: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    /// The agent answers `SendStreamingMessage` with SSE.
    #[serde(default)]
    pub streaming: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSkill {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// Who wrote a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Agent,
    Unspecified,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "ROLE_USER",
            Self::Agent => "ROLE_AGENT",
            Self::Unspecified => "ROLE_UNSPECIFIED",
        }
    }
}

impl Serialize for Role {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Role {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(match normalize_enum(&s, "ROLE_").as_str() {
            "user" => Self::User,
            "agent" => Self::Agent,
            _ => Self::Unspecified,
        })
    }
}

/// `TASK_STATE_INPUT_REQUIRED` and `input-required` both read as
/// `input-required`.
fn normalize_enum(s: &str, prefix: &str) -> String {
    s.strip_prefix(prefix)
        .unwrap_or(s)
        .to_ascii_lowercase()
        .replace('_', "-")
}

/// Where a task is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskState {
    Submitted,
    Working,
    InputRequired,
    AuthRequired,
    Completed,
    Failed,
    Canceled,
    Rejected,
    /// A state this build does not know, as written.
    Unknown(String),
}

impl TaskState {
    pub fn parse(s: &str) -> Self {
        match normalize_enum(s, "TASK_STATE_").as_str() {
            "submitted" => Self::Submitted,
            "working" => Self::Working,
            "input-required" => Self::InputRequired,
            "auth-required" => Self::AuthRequired,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "canceled" | "cancelled" => Self::Canceled,
            "rejected" => Self::Rejected,
            _ => Self::Unknown(s.to_owned()),
        }
    }

    pub fn as_wire(&self) -> &str {
        match self {
            Self::Submitted => "TASK_STATE_SUBMITTED",
            Self::Working => "TASK_STATE_WORKING",
            Self::InputRequired => "TASK_STATE_INPUT_REQUIRED",
            Self::AuthRequired => "TASK_STATE_AUTH_REQUIRED",
            Self::Completed => "TASK_STATE_COMPLETED",
            Self::Failed => "TASK_STATE_FAILED",
            Self::Canceled => "TASK_STATE_CANCELED",
            Self::Rejected => "TASK_STATE_REJECTED",
            Self::Unknown(s) => s,
        }
    }

    /// The task is over: nothing more will happen to it.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Canceled | Self::Rejected
        )
    }

    /// The task waits on the client: a later message with its `taskId`
    /// continues it.
    pub fn is_interrupted(&self) -> bool {
        matches!(self, Self::InputRequired | Self::AuthRequired)
    }
}

impl fmt::Display for TaskState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Submitted => "submitted",
            Self::Working => "working",
            Self::InputRequired => "input-required",
            Self::AuthRequired => "auth-required",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
            Self::Rejected => "rejected",
            Self::Unknown(s) => s,
        };
        f.write_str(s)
    }
}

impl Serialize for TaskState {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_wire())
    }
}

impl<'de> Deserialize<'de> for TaskState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::parse(&String::deserialize(deserializer)?))
    }
}

/// One piece of a message or artifact. Exactly one of `text`, `data`,
/// `url` or `raw` is set.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Part {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
}

impl Part {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: Some(text.into()),
            ..Self::default()
        }
    }
}

/// The text of `parts`, joined by blank lines. Structured data is shown as
/// compact JSON and a file as its URL; raw bytes are left out.
pub fn parts_text(parts: &[Part]) -> String {
    parts
        .iter()
        .filter_map(|p| {
            p.text
                .clone()
                .or_else(|| p.data.as_ref().map(Value::to_string))
                .or_else(|| p.url.clone())
        })
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub role: Role,
    #[serde(default)]
    pub parts: Vec<Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reference_task_ids: Vec<String>,
}

impl Message {
    /// A user message carrying `text`.
    pub fn user(message_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            message_id: message_id.into(),
            context_id: None,
            task_id: None,
            role: Role::User,
            parts: vec![Part::text(text)],
            metadata: None,
            reference_task_ids: Vec::new(),
        }
    }

    pub fn text(&self) -> String {
        parts_text(&self.parts)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatus {
    pub state: TaskState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}

impl TaskStatus {
    /// The text of the status message, if it has one.
    pub fn text(&self) -> Option<String> {
        self.message
            .as_ref()
            .map(Message::text)
            .filter(|t| !t.is_empty())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    #[serde(default)]
    pub artifact_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub parts: Vec<Part>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_id: Option<String>,
    pub status: TaskStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<Artifact>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatusUpdateEvent {
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_id: Option<String>,
    pub status: TaskStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskArtifactUpdateEvent {
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_id: Option<String>,
    pub artifact: Artifact,
    /// Append these parts to the artifact with the same id seen before.
    #[serde(default)]
    pub append: bool,
    #[serde(default)]
    pub last_chunk: bool,
}

/// `SendMessage`'s result, and each event of `SendStreamingMessage`:
/// exactly one field is set.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<Task>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_update: Option<TaskStatusUpdateEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_update: Option<TaskArtifactUpdateEvent>,
}

/// A [`StreamResponse`] as the one thing it carries.
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    Task(Task),
    Message(Message),
    Status(TaskStatusUpdateEvent),
    Artifact(TaskArtifactUpdateEvent),
}

impl StreamResponse {
    pub fn into_update(self) -> Option<Update> {
        if let Some(t) = self.task {
            return Some(Update::Task(t));
        }
        if let Some(m) = self.message {
            return Some(Update::Message(m));
        }
        if let Some(s) = self.status_update {
            return Some(Update::Status(s));
        }
        self.artifact_update.map(Update::Artifact)
    }
}

/// `SendMessage` / `SendStreamingMessage` params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageRequest {
    pub message: Message,
}

/// `GetTask` / `CancelTask` params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskIdParams {
    pub id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RpcRequest<'a, P: Serialize> {
    pub jsonrpc: &'static str,
    pub id: &'a str,
    pub method: &'a str,
    pub params: P,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RpcResponse {
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    /// Whether a refused message was refused because the agent is busy. A2A
    /// has no code for it: Basis marks an unsupported operation. Only the
    /// answer to a send may be read this way.
    pub(crate) fn marks_busy(&self) -> bool {
        self.code == -32004
            && self
                .data
                .as_ref()
                .and_then(Value::as_array)
                .is_some_and(|details| {
                    details.iter().any(|detail| {
                        detail["@type"] == "type.googleapis.com/google.rpc.ErrorInfo"
                            && detail["domain"] == "a2a-protocol.org"
                            && detail["reason"] == "UNSUPPORTED_OPERATION"
                            && detail["metadata"]["basisReason"] == "AGENT_BUSY"
                    })
                })
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "A2A error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for RpcError {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_exact_mark_says_the_agent_is_busy() {
        let marked = json!({"code": -32004, "message": "no", "data": [{
            "@type": "type.googleapis.com/google.rpc.ErrorInfo",
            "reason": "UNSUPPORTED_OPERATION",
            "domain": "a2a-protocol.org",
            "metadata": {"basisReason": "AGENT_BUSY"},
        }]});
        let busy = |error: &Value| {
            serde_json::from_value::<RpcError>(error.clone())
                .unwrap()
                .marks_busy()
        };
        assert!(busy(&marked));
        for (field, value) in [
            ("/code", json!(-32001)),
            ("/data", json!(null)),
            ("/data", json!([])),
            ("/data", json!("AGENT_BUSY")),
            ("/data/0/@type", json!("google.rpc.BadRequest")),
            ("/data/0/domain", json!("gateway.example")),
            ("/data/0/reason", json!("TASK_NOT_FOUND")),
            ("/data/0/metadata", json!("AGENT_BUSY")),
            ("/data/0/metadata/basisReason", json!("agent_busy")),
        ] {
            let mut other = marked.clone();
            *other.pointer_mut(field).unwrap() = value;
            assert!(!busy(&other), "{other}");
        }
    }

    #[test]
    fn states_read_in_both_spellings_and_write_v1() {
        for (wire, state) in [
            ("TASK_STATE_INPUT_REQUIRED", TaskState::InputRequired),
            ("input-required", TaskState::InputRequired),
            ("TASK_STATE_COMPLETED", TaskState::Completed),
            ("cancelled", TaskState::Canceled),
            ("TASK_STATE_WORKING", TaskState::Working),
        ] {
            let read: TaskState = serde_json::from_value(json!(wire)).unwrap();
            assert_eq!(read, state, "{wire}");
        }
        assert_eq!(
            serde_json::to_value(TaskState::InputRequired).unwrap(),
            json!("TASK_STATE_INPUT_REQUIRED")
        );
        assert_eq!(
            TaskState::parse("TASK_STATE_PAUSED"),
            TaskState::Unknown("TASK_STATE_PAUSED".into())
        );
    }

    #[test]
    fn a_user_message_is_written_as_v1() {
        let mut m = Message::user("m-1", "hello");
        m.context_id = Some("ctx".into());
        assert_eq!(
            serde_json::to_value(&m).unwrap(),
            json!({
                "messageId": "m-1",
                "contextId": "ctx",
                "role": "ROLE_USER",
                "parts": [{"text": "hello"}],
            })
        );
    }

    #[test]
    fn the_card_names_its_jsonrpc_interface() {
        let card: AgentCard = serde_json::from_value(json!({
            "name": "Geo",
            "description": "Routes",
            "supportedInterfaces": [
                {"url": "https://geo.example/grpc", "protocolBinding": "GRPC"},
                {"url": "https://geo.example/a2a/v1", "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}
            ],
            "capabilities": {"streaming": true},
            "skills": [{"id": "r", "name": "Route", "description": "plans", "tags": ["maps"]}]
        }))
        .unwrap();
        assert_eq!(card.jsonrpc_url(), Some("https://geo.example/a2a/v1"));
        assert!(card.capabilities.streaming);

        let old: AgentCard =
            serde_json::from_value(json!({"name": "Old", "url": "https://old.example/rpc"}))
                .unwrap();
        assert_eq!(old.jsonrpc_url(), Some("https://old.example/rpc"));
        let grpc: AgentCard = serde_json::from_value(
            json!({"name": "G", "url": "https://g.example", "preferredTransport": "GRPC"}),
        )
        .unwrap();
        assert_eq!(grpc.jsonrpc_url(), None);
    }

    #[test]
    fn parts_render_text_data_and_urls() {
        let parts = vec![
            Part::text(" one "),
            Part {
                data: Some(json!({"a": 1})),
                ..Part::default()
            },
            Part {
                url: Some("https://x.example/f.pdf".into()),
                ..Part::default()
            },
            Part {
                raw: Some("AAAA".into()),
                ..Part::default()
            },
        ];
        assert_eq!(
            parts_text(&parts),
            "one\n\n{\"a\":1}\n\nhttps://x.example/f.pdf"
        );
    }
}
