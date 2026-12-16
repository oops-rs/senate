//! Delivery into the stdio connection owned by `senate acp`
//! ([`crate::acp`]). The bridge submits a prompt, or a person's answer to a
//! waiting permission request, on a private per-session Unix socket; the
//! owner speaks standard ACP to the agent.

use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncWrite, AsyncWriteExt, BufReader};

use super::{Batch, DeliveryAdapter, DeliveryOutcome};
use crate::approvals::Decision;
use crate::ipc;
use crate::local;
use crate::session::{Runtime, Session};

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Push {
    pub session_id: String,
    pub expires_at_ms: i64,
    pub text: String,
}

/// A person's answer to a permission request the session reported.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RemoteAnswer {
    pub session_id: String,
    pub permission: u64,
    pub decision: Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum SocketRequest {
    Answer { answer: RemoteAnswer },
    Push(Push),
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Receipt {
    Accepted,
    Busy,
    WrongSession,
    Answered(Decision),
    NotWaiting,
}

#[derive(Clone, Debug)]
pub struct AcpAdapter {
    pub timeout: Duration,
}

#[async_trait]
impl DeliveryAdapter for AcpAdapter {
    fn name(&self) -> &'static str {
        "acp"
    }

    fn can_push(&self, session: &Session) -> bool {
        session.runtime == Runtime::Acp && session.socket.is_some()
    }

    async fn deliver(&self, session: &Session, batch: &Batch) -> DeliveryOutcome {
        if session.runtime != Runtime::Acp {
            return DeliveryOutcome::unavailable("not an ACP session");
        }
        let Some(path) = &session.socket else {
            return DeliveryOutcome::unavailable("no ACP client socket");
        };
        let push = SocketRequest::Push(Push {
            session_id: session.session_id.clone(),
            expires_at_ms: chrono::Utc::now()
                .timestamp_millis()
                .saturating_add(i64::try_from(self.timeout.as_millis()).unwrap_or(i64::MAX)),
            text: batch.text.clone(),
        });
        match tokio::time::timeout(self.timeout, exchange(path, &push)).await {
            Ok(Ok(Receipt::Accepted)) => DeliveryOutcome::Injected,
            Ok(Ok(Receipt::Busy)) => {
                DeliveryOutcome::unavailable("ACP session already has an active turn")
            }
            Ok(Ok(Receipt::WrongSession)) => DeliveryOutcome::Unavailable {
                reason: "ACP socket belongs to a different session".into(),
                unreachable: true,
            },
            Ok(Ok(_)) => DeliveryOutcome::unavailable("invalid ACP delivery receipt"),
            Ok(Err(outcome)) => outcome,
            Err(_) => DeliveryOutcome::unavailable("ACP client did not acknowledge delivery"),
        }
    }
}

pub(crate) fn from_daemon(stream: &local::Stream, registered: Option<u32>) -> bool {
    registered.is_some() && peer_pid(stream) == registered
}

pub(crate) fn peer_pid(stream: &local::Stream) -> Option<u32> {
    #[cfg(unix)]
    let peer = stream
        .peer_cred()
        .ok()
        .filter(|cred| cred.uid() == rustix::process::geteuid().as_raw())
        .and_then(|cred| cred.pid())
        .and_then(|pid| u32::try_from(pid).ok());
    #[cfg(windows)]
    let peer = Some(stream.peer_pid());
    peer.filter(|pid| *pid != 0)
}

/// Send one request to the session's socket and read its receipt.
async fn exchange(path: &Path, request: &SocketRequest) -> Result<Receipt, DeliveryOutcome> {
    if !crate::testenv::confined(path) {
        return Err(DeliveryOutcome::unavailable(
            "ACP socket is outside the isolated test directory",
        ));
    }
    let stream = local::Stream::connect(path).await.map_err(|e| {
        let gone = matches!(
            e.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
        );
        DeliveryOutcome::Unavailable {
            reason: e.to_string(),
            unreachable: gone,
        }
    })?;
    let mut stream = BufReader::new(stream);
    write_json(stream.get_mut(), request)
        .await
        .map_err(|e| DeliveryOutcome::unavailable(e.to_string()))?;
    let line = ipc::read_line(&mut stream)
        .await
        .map_err(|e| DeliveryOutcome::unavailable(e.to_string()))?
        .ok_or_else(|| DeliveryOutcome::unavailable("ACP client disconnected"))?;
    serde_json::from_str::<Receipt>(&line)
        .map_err(|_| DeliveryOutcome::unavailable("invalid ACP receipt"))
}

/// Answer permission request `answer.permission` in the session at `socket`.
pub(crate) async fn answer(socket: &Path, answer: RemoteAnswer) -> Result<(), String> {
    let expected = answer.decision;
    let request = SocketRequest::Answer { answer };
    match tokio::time::timeout(Duration::from_secs(3), exchange(socket, &request)).await {
        Ok(Ok(Receipt::Answered(actual))) if actual == expected => Ok(()),
        Ok(Ok(Receipt::NotWaiting)) => {
            Err("the ACP permission request no longer waits: it was answered first".into())
        }
        Ok(Ok(other)) => Err(format!("the ACP session refused the answer ({other:?})")),
        Ok(Err(DeliveryOutcome::Unavailable { reason, .. })) => {
            Err(format!("the ACP session is unreachable: {reason}"))
        }
        Ok(Err(_)) => Err("the ACP session is unreachable".into()),
        Err(_) => Err("the ACP session did not acknowledge the answer".into()),
    }
}

pub(crate) async fn write_json(
    out: &mut (impl AsyncWrite + Unpin),
    value: &impl Serialize,
) -> anyhow::Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    anyhow::ensure!(
        bytes.len() < ipc::MAX_LINE,
        "ACP message exceeds the line limit"
    );
    bytes.push(b'\n');
    out.write_all(&bytes).await?;
    out.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn private_socket_requires_registered_daemon() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap();
        let _enter = rt.enter();
        let (socket, _other) = local::Stream::pair().unwrap();
        assert!(!from_daemon(&socket, None));
        assert!(!from_daemon(&socket, Some(0)));
    }

    #[test]
    fn pushes_and_answers_share_the_socket_without_a_tag() {
        let push: SocketRequest =
            serde_json::from_str(r#"{"session_id":"acp:x","expires_at_ms":1,"text":"hi"}"#)
                .unwrap();
        assert!(matches!(push, SocketRequest::Push(Push { text, .. }) if text == "hi"));
        let answer = serde_json::to_string(&SocketRequest::Answer {
            answer: RemoteAnswer {
                session_id: "acp:x".into(),
                permission: 3,
                decision: Decision::Deny,
                actor: None,
            },
        })
        .unwrap();
        let back: SocketRequest = serde_json::from_str(&answer).unwrap();
        assert!(
            matches!(back, SocketRequest::Answer { answer } if answer.permission == 3 && answer.decision == Decision::Deny)
        );
    }
}
