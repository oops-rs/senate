//! JSON-RPC 2.0 over newline-delimited JSON, as ACP's stdio transport uses it.
//!
//! A reader task turns the agent's output into [`Incoming`] messages and a
//! writer task serializes [`Outgoing`] ones, so neither side can block the
//! session loop or lose half a frame to a cancelled read.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

/// One message may carry a whole file; refuse anything larger.
pub const MAX_FRAME: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(-32601, format!("method not found: {method}"))
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(-32602, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(-32603, message)
    }

    fn of(value: &Value) -> Self {
        Self {
            code: value.get("code").and_then(Value::as_i64).unwrap_or(-32603),
            message: value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("error")
                .to_owned(),
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    /// The agent asks the client; answer with [`Outgoing::respond`].
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    /// The answer to a request this client sent with a numeric ID.
    Response {
        id: u64,
        result: Result<Value, RpcError>,
    },
}

impl Incoming {
    pub fn parse(frame: &Value) -> Option<Self> {
        let method = frame.get("method").and_then(Value::as_str);
        let params = frame.get("params").cloned().unwrap_or(Value::Null);
        match (method, frame.get("id")) {
            (Some(method), Some(id)) if !id.is_null() => Some(Self::Request {
                id: id.clone(),
                method: method.to_owned(),
                params,
            }),
            (Some(method), _) => Some(Self::Notification {
                method: method.to_owned(),
                params,
            }),
            (None, Some(id)) => Some(Self::Response {
                id: id.as_u64()?,
                result: match frame.get("error") {
                    Some(error) if !error.is_null() => Err(RpcError::of(error)),
                    _ => Ok(frame.get("result").cloned().unwrap_or(Value::Null)),
                },
            }),
            (None, None) => None,
        }
    }
}

/// The sending half: cheap to clone, usable from any task.
#[derive(Debug, Clone)]
pub struct Outgoing {
    frames: mpsc::UnboundedSender<Value>,
}

impl Outgoing {
    fn send(&self, frame: Value) -> anyhow::Result<()> {
        self.frames
            .send(frame)
            .map_err(|_| anyhow::anyhow!("the ACP connection is closed"))
    }

    pub fn request(&self, id: u64, method: &str, params: Value) -> anyhow::Result<()> {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
    }

    pub fn notify(&self, method: &str, params: Value) -> anyhow::Result<()> {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    pub fn respond(&self, id: Value, result: Result<Value, RpcError>) -> anyhow::Result<()> {
        self.send(match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        })
    }
}

/// Start the reader and writer tasks over a transport. The receiver ends
/// after the reader's end of stream, with an error for a broken frame.
pub fn connect<R, W>(
    reader: R,
    writer: W,
) -> (Outgoing, mpsc::UnboundedReceiver<anyhow::Result<Incoming>>)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (frames, mut queued) = mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        let mut writer = writer;
        while let Some(frame) = queued.recv().await {
            let Ok(mut bytes) = serde_json::to_vec(&frame) else {
                continue;
            };
            bytes.push(b'\n');
            if writer.write_all(&bytes).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    });
    let (send, incoming) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = (&mut reader)
                .take(MAX_FRAME as u64 + 1)
                .read_until(b'\n', &mut line)
                .await;
            let frame = match read {
                Ok(0) => break,
                Err(error) => Err(anyhow::Error::from(error)),
                Ok(_) if line.len() > MAX_FRAME => Err(anyhow::anyhow!(
                    "the agent sent a message over {MAX_FRAME} bytes"
                )),
                Ok(_) => {
                    let text = String::from_utf8_lossy(&line);
                    let text = text.trim();
                    if text.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<Value>(text) {
                        Ok(value) => match Incoming::parse(&value) {
                            Some(message) => Ok(message),
                            None => continue,
                        },
                        // Agents may log to stdout by mistake; skip the line.
                        Err(_) => {
                            tracing::debug!(line = %text, "skipping a non-JSON line from the ACP agent");
                            continue;
                        }
                    }
                }
            };
            let failed = frame.is_err();
            if send.send(frame).is_err() || failed {
                break;
            }
        }
    });
    (Outgoing { frames }, incoming)
}

use tokio::io::AsyncReadExt as _;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_round_trip_and_garbage_lines_are_skipped() {
        let (client, agent) = tokio::io::duplex(1024);
        let (agent_read, mut agent_write) = tokio::io::split(agent);
        let (client_read, client_write) = tokio::io::split(client);
        let (out, mut incoming) = connect(client_read, client_write);
        out.request(1, "initialize", json!({"protocolVersion": 1}))
            .unwrap();
        let mut agent_lines = BufReader::new(agent_read).lines();
        let sent: Value =
            serde_json::from_str(&agent_lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(sent["method"], "initialize");
        assert_eq!(sent["id"], 1);
        agent_write
            .write_all(b"booting...\n\n{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n{\"jsonrpc\":\"2.0\",\"id\":\"r\",\"method\":\"fs/read_text_file\",\"params\":{}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"error\":{\"code\":-1,\"message\":\"no\"}}\n")
            .await
            .unwrap();
        assert_eq!(
            incoming.recv().await.unwrap().unwrap(),
            Incoming::Response {
                id: 1,
                result: Ok(json!({"ok": true}))
            }
        );
        assert!(matches!(
            incoming.recv().await.unwrap().unwrap(),
            Incoming::Request { method, .. } if method == "fs/read_text_file"
        ));
        assert_eq!(
            incoming.recv().await.unwrap().unwrap(),
            Incoming::Response {
                id: 2,
                result: Err(RpcError::new(-1, "no"))
            }
        );
        drop(agent_write);
        drop(agent_lines);
        assert!(incoming.recv().await.is_none());
    }
}
