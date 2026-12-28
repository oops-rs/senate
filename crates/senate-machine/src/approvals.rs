//! The approvals relay carries Codex app-server approval requests.
//! Independently started sessions can be answered by the desktop app or
//! the TUI. Hosted sessions feed the daemon's read-only approval observer.
//!
//! For each live Codex session the daemon keeps one persistent app-server
//! connection (the pushes of [`crate::delivery::codex`] stay one connection
//! each). After `initialize` it sends `thread/resume {threadId,
//! excludeTurns: true}`, which for a running thread rejoins it rather than
//! loading anything, so the connection receives the thread's events,
//! including the app-server's *server requests* for approval:
//!
//! | method | params | `result` (see [`decision_value`]) |
//! | --- | --- | --- |
//! | `item/commandExecution/requestApproval` | `threadId`, `turnId`, `itemId`, `command?`, `cwd?`, `reason?` | `{decision: accept \| acceptForSession \| decline \| cancel}` |
//! | `item/fileChange/requestApproval` | `threadId`, `turnId`, `itemId`, `reason?`, `grantRoot?` | same |
//! | `applyPatchApproval` (legacy) | `conversationId`, `callId`, `fileChanges`, `reason?` | `{decision: approved \| approved_for_session \| {denied: {rejection}} \| abort}` |
//! | `execCommandApproval` (legacy) | `conversationId`, `callId`, `command`, `cwd`, `reason?` | same |
//!
//! Each becomes a pending [`Approval`] with id `<thread>:<request id>`.
//! [`Relay::answer`] sends the JSON-RPC response on that connection. When
//! any client answers, the app-server notifies every client with
//! `serverRequest/resolved {threadId, requestId}`; the relay then drops the
//! approval, so an answer from the TUI shows up as
//! [`ResolvedBy::Elsewhere`] and a late answer from the app is refused as
//! already resolved. A dropped connection drops its approvals
//! ([`ResolvedBy::Gone`]) and is retried with backoff while the session is
//! live. Other server requests (user input, elicitations, permission
//! profiles) are left to the TUI.
//!
//! On Codex 0.170.0, an observer connected with `thread/resume` receives
//! new requests and any pending requests replayed on reconnect.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

use crate::delivery::codex::ws::{Incoming, WsWriter};
use crate::delivery::codex::{AppServer, CodexError, Transport};
use crate::host_approval::{
    CodexApprovalOutcome, CodexApprovalSignal, CodexPrompt, PromptDecision, observed_at, tool_label,
};
use crate::ipc::WatchEvent;

/// Server-request methods relayed.
pub const APPROVAL_METHODS: [&str; 4] = [
    "item/commandExecution/requestApproval",
    "item/fileChange/requestApproval",
    "applyPatchApproval",
    "execCommandApproval",
];
/// The notification that a server request was answered (by anyone).
pub const RESOLVED: &str = "serverRequest/resolved";
/// Bound on connecting and subscribing.
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalKind {
    /// Run a command (`item/commandExecution/requestApproval`).
    Command,
    /// Change files (`item/fileChange/requestApproval`).
    FileChange,
    /// Legacy `applyPatchApproval`.
    Patch,
    /// Legacy `execCommandApproval`.
    Exec,
    /// An ACP agent's other tool call (`session/request_permission`).
    Tool,
}

impl ApprovalKind {
    fn of(method: &str) -> Option<Self> {
        match method {
            "item/commandExecution/requestApproval" => Some(Self::Command),
            "item/fileChange/requestApproval" => Some(Self::FileChange),
            "applyPatchApproval" => Some(Self::Patch),
            "execCommandApproval" => Some(Self::Exec),
            _ => None,
        }
    }

    fn legacy(self) -> bool {
        matches!(self, Self::Patch | Self::Exec)
    }
}

/// A Codex approval request waiting for an answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Approval {
    /// `<thread>:<JSON-RPC request id>`.
    pub id: String,
    /// The Codex session (thread) asking.
    pub session_id: String,
    pub kind: ApprovalKind,
    pub method: String,
    /// One line for a list: `run: cargo test`, `apply patch: 2 files`.
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Files a patch touches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// The request's params as Codex sent them.
    pub params: Value,
    pub received_at: DateTime<Utc>,
}

/// An answer to an [`Approval`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    /// Allow, and stop asking for the same thing this session.
    AllowForSession,
    /// Refuse; the turn goes on.
    Deny,
    /// Refuse and interrupt the turn.
    Cancel,
}

/// Who answered an approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedBy {
    /// An IPC client of this bridge (`approve`).
    Bridge,
    /// The TUI, or another app-server client.
    Elsewhere,
    /// The connection or the session went away first.
    Gone,
}

/// The JSON-RPC `result` that answers `method` with `decision`.
pub fn decision_value(kind: ApprovalKind, decision: Decision) -> Value {
    let decision = if kind.legacy() {
        match decision {
            Decision::Allow => json!("approved"),
            Decision::AllowForSession => json!("approved_for_session"),
            Decision::Deny => {
                json!({"denied": {"rejection": "denied from the Senate desktop app"}})
            }
            Decision::Cancel => json!("abort"),
        }
    } else {
        match decision {
            Decision::Allow => json!("accept"),
            Decision::AllowForSession => json!("acceptForSession"),
            Decision::Deny => json!("decline"),
            Decision::Cancel => json!("cancel"),
        }
    };
    json!({ "decision": decision })
}

/// `<thread>:<request id>` (a string id as is, a number in decimal).
pub fn approval_id(thread: &str, rpc_id: &Value) -> String {
    match rpc_id {
        Value::String(s) => format!("{thread}:{s}"),
        other => format!("{thread}:{other}"),
    }
}

fn text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Array(parts) => {
            let words: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
            (!words.is_empty()).then(|| words.join(" "))
        }
        _ => None,
    }
}

/// The approval a server request asks for, if it is one.
pub fn parse_request(thread: &str, msg: &Value) -> Option<(Value, Approval)> {
    let method = msg.get("method")?.as_str()?;
    let kind = ApprovalKind::of(method)?;
    let rpc_id = msg.get("id")?.clone();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let command = params.get("command").and_then(text);
    let cwd = params.get("cwd").and_then(text);
    let reason = params.get("reason").and_then(text);
    let files: Vec<String> = params
        .get("fileChanges")
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    let summary = match kind {
        ApprovalKind::Command | ApprovalKind::Exec => {
            format!("run: {}", command.as_deref().unwrap_or("a command"))
        }
        ApprovalKind::FileChange => match params.get("grantRoot").and_then(text) {
            Some(root) => format!("change files (write access under {root})"),
            None => "change files".to_string(),
        },
        ApprovalKind::Patch => match files.len() {
            0 => "apply a patch".to_string(),
            1 => format!("apply a patch to {}", files[0]),
            n => format!("apply a patch to {n} files"),
        },
        // Never a Codex request.
        ApprovalKind::Tool => "use a tool".to_string(),
    };
    Some((
        rpc_id.clone(),
        Approval {
            id: approval_id(thread, &rpc_id),
            session_id: thread.to_string(),
            kind,
            method: method.to_string(),
            summary,
            command,
            cwd,
            reason,
            files,
            params,
            received_at: Utc::now(),
        },
    ))
}

struct Pending {
    approval: Approval,
    hosted: Option<CodexPrompt>,
    answerer: Answerer,
}

/// Where an answer goes.
enum Answerer {
    /// The Codex app-server connection that asked, and its request's ID.
    Codex {
        rpc_id: Value,
        writer: Arc<tokio::sync::Mutex<WsWriter>>,
    },
    /// The `senate acp` process that reported the request, on its socket.
    Acp {
        socket: std::path::PathBuf,
        permission: u64,
        incarnation: u64,
        request: AcpRequest,
    },
}

/// The pending approvals of every live Codex session, and the connections
/// that hear them.
pub struct Relay {
    transport: Transport,
    routes: crate::delivery::codex::Routes,
    backoff: (Duration, Duration),
    events: broadcast::Sender<WatchEvent>,
    hosted: Option<mpsc::UnboundedSender<CodexApprovalSignal>>,
    pending: Mutex<BTreeMap<String, Pending>>,
    subscribers: Mutex<HashMap<String, (Transport, JoinHandle<()>)>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Only the category and offered decisions leave the adapter.
pub(crate) struct AcpRequest {
    pub(crate) kind: agentamer::acp::ToolKind,
    pub(crate) decisions: Vec<Decision>,
    pub(crate) current: Box<dyn Fn() -> bool + Send + Sync>,
}

impl Relay {
    /// `backoff`: first and longest wait between reconnects.
    pub fn new(
        transport: Transport,
        backoff: (Duration, Duration),
        events: broadcast::Sender<WatchEvent>,
    ) -> Self {
        Self {
            transport,
            routes: Default::default(),
            backoff,
            events,
            hosted: None,
            pending: Mutex::new(BTreeMap::new()),
            subscribers: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn with_routes(mut self, routes: crate::delivery::codex::Routes) -> Self {
        self.routes = routes;
        self
    }

    pub(crate) fn with_host_observer(
        mut self,
        observer: mpsc::UnboundedSender<CodexApprovalSignal>,
    ) -> Self {
        self.hosted = Some(observer);
        self
    }

    fn resolved_for_host(
        &self,
        session_id: &str,
        request_id: Option<String>,
        outcome: CodexApprovalOutcome,
    ) {
        if let Some(observer) = &self.hosted {
            let _ = observer.send(CodexApprovalSignal::Resolved {
                session_id: session_id.to_owned(),
                request_id,
                outcome,
                at: observed_at(),
            });
        }
    }

    /// The host observer reconciles this read-only snapshot, including
    /// requests first seen before a launch finished publishing.
    pub(crate) fn hosted_prompts(&self) -> Vec<CodexPrompt> {
        self.remove_acp(|_, _, _| false);
        lock(&self.pending)
            .values()
            .filter_map(|pending| pending.hosted.clone())
            .collect()
    }

    fn publish(&self, event: WatchEvent) {
        // No watcher is not an error.
        let _ = self.events.send(event);
    }

    /// Keep one subscriber per session in `sessions`, and only those.
    pub fn reconcile(self: &Arc<Self>, sessions: &[String]) {
        let mut subscribers = lock(&self.subscribers);
        let gone: Vec<String> = subscribers
            .iter()
            .filter(|(session, (route, _))| {
                !sessions.contains(session)
                    || self.routes.select(session, &self.transport) != *route
            })
            .map(|(session, _)| session.clone())
            .collect();
        for session in gone {
            if let Some((_, task)) = subscribers.remove(&session) {
                task.abort();
            }
            self.drop_session(&session);
        }
        for session in sessions {
            subscribers.entry(session.clone()).or_insert_with(|| {
                let route = self.routes.select(session, &self.transport);
                let task = tokio::spawn(self.clone().subscribe(session.clone(), route.clone()));
                (route, task)
            });
        }
    }

    /// A `senate acp` session reports a permission request waiting for a
    /// person; `socket` is where its answer goes.
    pub(crate) fn acp_opened(
        &self,
        session_id: &str,
        permission: u64,
        incarnation: u64,
        socket: std::path::PathBuf,
        request: AcpRequest,
    ) -> Result<(), String> {
        let summary = format!("ACP {:?}", request.kind);
        let approval_kind = match request.kind {
            agentamer::acp::ToolKind::Execute => ApprovalKind::Command,
            kind if kind.is_edit() => ApprovalKind::FileChange,
            _ => ApprovalKind::Tool,
        };
        let id = format!("{session_id}:acp-{incarnation}-{permission}");
        let approval = Approval {
            id: id.clone(),
            session_id: session_id.to_owned(),
            kind: approval_kind,
            method: "session/request_permission".into(),
            summary: summary.clone(),
            command: None,
            cwd: None,
            reason: None,
            files: Vec::new(),
            params: Value::Null,
            received_at: Utc::now(),
        };
        let prompt = CodexPrompt {
            session_id: session_id.to_owned(),
            request_id: id.clone(),
            at: observed_at(),
            tool: summary,
            kind: approval_kind.into(),
        };
        let mut pending = lock(&self.pending);
        if !(request.current)() {
            return Err("stale ACP adapter".into());
        }
        if let Some(entry) = pending.get(&id) {
            return match &entry.answerer {
                Answerer::Acp {
                    socket: old,
                    request: original,
                    ..
                } if *old == socket
                    && original.kind == request.kind
                    && original.decisions == request.decisions =>
                {
                    Ok(())
                }
                _ => Err("conflicting ACP permission".into()),
            };
        }
        pending.insert(
            id.clone(),
            Pending {
                approval: approval.clone(),
                hosted: Some(prompt.clone()),
                answerer: Answerer::Acp {
                    socket,
                    permission,
                    incarnation,
                    request,
                },
            },
        );
        if let Some(observer) = &self.hosted {
            let _ = observer.send(CodexApprovalSignal::Opened(prompt));
        }
        self.publish(WatchEvent::ApprovalRequested(Box::new(approval)));
        Ok(())
    }

    pub(crate) fn acp_closed(
        &self,
        session_id: &str,
        permission: u64,
        incarnation: u64,
        socket: &std::path::Path,
    ) {
        let id = format!("{session_id}:acp-{incarnation}-{permission}");
        self.remove_acp(|pending, path, _| pending.id == id && path == socket);
    }

    pub(crate) fn drop_acp(&self, s: &crate::session::Session) {
        if s.runtime == crate::session::Runtime::Acp {
            self.remove_acp(|approval, path, inc| {
                approval.session_id == s.session_id
                    && inc == s.incarnation
                    && s.socket.as_deref() == Some(path)
            });
        }
    }

    fn remove_acp(&self, remove: impl Fn(&Approval, &std::path::Path, u64) -> bool) {
        lock(&self.pending).retain(|id, p| {
            if let Answerer::Acp {
                socket,
                incarnation,
                request,
                ..
            } = &p.answerer
                && (remove(&p.approval, socket, *incarnation) || !(request.current)())
            {
                let session_id = &p.approval.session_id;
                self.resolved_for_host(
                    session_id,
                    Some(id.clone()),
                    CodexApprovalOutcome::ResolvedElsewhere,
                );
                self.publish(WatchEvent::ApprovalResolved {
                    id: id.clone(),
                    session_id: session_id.clone(),
                    by: ResolvedBy::Elsewhere,
                    decision: None,
                });
                return false;
            }
            true
        });
    }

    /// Stop every subscriber (daemon shutdown).
    pub fn stop_all(&self) {
        for (_, (_, task)) in lock(&self.subscribers).drain() {
            task.abort();
        }
    }

    /// The only runtime fields required by the public approval projection.
    pub(crate) fn observe_inputs(&self) -> Vec<(String, String, ApprovalKind, DateTime<Utc>)> {
        self.remove_acp(|_, _, _| false);
        lock(&self.pending)
            .values()
            .map(|pending| {
                let approval = &pending.approval;
                (
                    approval.id.clone(),
                    approval.session_id.clone(),
                    approval.kind,
                    approval.received_at,
                )
            })
            .collect()
    }

    /// Pending approvals, oldest first.
    pub fn list(&self) -> Vec<Approval> {
        self.remove_acp(|_, _, _| false);
        let mut out: Vec<Approval> = lock(&self.pending)
            .values()
            .map(|p| p.approval.clone())
            .collect();
        out.sort_by_key(|a| a.received_at);
        out
    }

    /// Answer approval `id`. Fails when it is not pending (answered
    /// elsewhere first, or its session went away).
    pub async fn answer(&self, id: &str, decision: Decision) -> Result<Approval, String> {
        self.answer_with(id, decision, None, |_| Ok(())).await
    }

    pub(crate) async fn answer_with(
        &self,
        id: &str,
        decision: Decision,
        actor: Option<String>,
        check: impl FnOnce(&Approval) -> Result<(), String>,
    ) -> Result<Approval, String> {
        let pending = {
            let mut requests = lock(&self.pending);
            let Some(entry) = requests.get(id) else {
                return Err(format!(
                    "no pending approval {id}: it was answered elsewhere first, or its session is gone"
                ));
            };
            if let Answerer::Acp { request, .. } = &entry.answerer {
                if !(request.current)() {
                    return Err("stale ACP adapter".into());
                }
                if !request.decisions.contains(&decision) {
                    return Err("ACP decision not offered".into());
                }
            }
            check(&entry.approval)?;
            // The check runs while this same request is still in the map.
            requests
                .remove(id)
                .ok_or_else(|| format!("no pending approval {id}"))?
        };
        let sent = match &pending.answerer {
            Answerer::Codex { rpc_id, writer } => {
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "result": decision_value(pending.approval.kind, decision),
                });
                writer
                    .lock()
                    .await
                    .send_text(&response.to_string())
                    .await
                    .map_err(|e| format!("the Codex app-server connection failed: {e}"))
            }
            Answerer::Acp {
                socket, permission, ..
            } => {
                crate::delivery::acp::answer(
                    socket,
                    crate::delivery::acp::RemoteAnswer {
                        session_id: pending.approval.session_id.clone(),
                        permission: *permission,
                        decision,
                        actor: actor.clone(),
                    },
                )
                .await
            }
        };
        match sent {
            Ok(()) => {
                if pending.hosted.is_some() {
                    self.resolved_for_host(
                        &pending.approval.session_id,
                        Some(id.to_owned()),
                        CodexApprovalOutcome::Answered(PromptDecision { decision, actor }),
                    );
                }
                self.publish(WatchEvent::ApprovalResolved {
                    id: id.to_string(),
                    session_id: pending.approval.session_id.clone(),
                    by: ResolvedBy::Bridge,
                    decision: Some(decision),
                });
                Ok(pending.approval)
            }
            Err(e) => {
                self.publish(WatchEvent::ApprovalResolved {
                    id: id.to_string(),
                    session_id: pending.approval.session_id.clone(),
                    by: ResolvedBy::Gone,
                    decision: None,
                });
                Err(e)
            }
        }
    }

    /// Forget every approval of `session` (it ended).
    pub(crate) fn drop_session(&self, session: &str) {
        let dropped: Vec<Approval> = {
            let mut pending = lock(&self.pending);
            let ids: Vec<String> = pending
                .iter()
                .filter(|(_, p)| p.approval.session_id == session)
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter()
                .filter_map(|id| pending.remove(id))
                .map(|p| p.approval)
                .collect()
        };
        for approval in dropped {
            self.publish(WatchEvent::ApprovalResolved {
                id: approval.id,
                session_id: approval.session_id,
                by: ResolvedBy::Gone,
                decision: None,
            });
        }
    }

    async fn subscribe(self: Arc<Self>, session: String, transport: Transport) {
        let (base, max) = self.backoff;
        let mut delay = base;
        loop {
            match self.listen(&session, &transport).await {
                Ok(()) => {
                    tracing::debug!(session, "the Codex approvals connection closed");
                    delay = base;
                }
                Err(e) => tracing::debug!(session, "no Codex approvals connection: {e}"),
            }
            self.drop_session(&session);
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(max);
        }
    }

    /// One connection: subscribe to the thread, then relay until it ends.
    async fn listen(&self, thread: &str, transport: &Transport) -> Result<(), CodexError> {
        let connect = async {
            let server = AppServer::connect(transport).await?;
            server.subscribe(thread).await
        };
        let mut sub = tokio::time::timeout(SUBSCRIBE_TIMEOUT, connect)
            .await
            .map_err(|_| CodexError::Timeout)??;
        if sub.approvals_clear {
            self.resolved_for_host(thread, None, CodexApprovalOutcome::Dismissed);
        }
        tracing::debug!(thread, "listening for Codex approvals");
        let writer = Arc::new(tokio::sync::Mutex::new(sub.writer));
        loop {
            match sub.reader.next().await? {
                Incoming::Text(text) => self.on_message(thread, &text, &writer),
                Incoming::Ping(payload) => writer.lock().await.pong(&payload).await?,
                Incoming::Close(payload) => {
                    let _ = writer.lock().await.close(&payload).await;
                    return Ok(());
                }
            }
        }
    }

    fn on_message(&self, thread: &str, text: &str, writer: &Arc<tokio::sync::Mutex<WsWriter>>) {
        let Ok(msg) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let method = msg.get("method").and_then(Value::as_str);
        if method == Some("thread/status/changed")
            && msg.pointer("/params/threadId").and_then(Value::as_str) == Some(thread)
            && msg.pointer("/params/status/type").and_then(Value::as_str) == Some("idle")
        {
            // Idle is positive evidence that the native approval no longer
            // waits. A broken connection alone does not tell us that.
            let mut pending = lock(&self.pending);
            pending.retain(|id, request| {
                if request.approval.session_id != thread {
                    return true;
                }
                if request.hosted.is_some() {
                    self.resolved_for_host(
                        thread,
                        Some(id.clone()),
                        CodexApprovalOutcome::Dismissed,
                    );
                }
                self.publish(WatchEvent::ApprovalResolved {
                    id: id.clone(),
                    session_id: thread.to_owned(),
                    by: ResolvedBy::Gone,
                    decision: None,
                });
                false
            });
            return;
        }
        if method == Some(RESOLVED) {
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            let of = params
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or(thread);
            let Some(request) = params.get("requestId") else {
                return;
            };
            let id = approval_id(of, request);
            if let Some(p) = lock(&self.pending).remove(&id) {
                tracing::info!(id, "a Codex approval was answered elsewhere");
                if p.hosted.is_some() {
                    self.resolved_for_host(
                        of,
                        Some(id.clone()),
                        CodexApprovalOutcome::ResolvedElsewhere,
                    );
                }
                self.publish(WatchEvent::ApprovalResolved {
                    id,
                    session_id: p.approval.session_id,
                    by: ResolvedBy::Elsewhere,
                    decision: None,
                });
            }
            return;
        }
        if let Some((rpc_id, approval)) = parse_request(thread, &msg) {
            let mut pending = lock(&self.pending);
            let reported = approval
                .params
                .get("threadId")
                .or_else(|| approval.params.get("conversationId"))
                .and_then(Value::as_str);
            let previous = pending
                .get(&approval.id)
                .and_then(|request| request.hosted.clone());
            // The desktop path retains its existing replacement and
            // notification behavior. Hosted observations keep the same
            // evidence for duplicate IDs on this subscriber.
            let hosted = previous.or_else(|| {
                reported
                    .is_none_or(|owner| owner == thread)
                    .then(|| CodexPrompt {
                        session_id: thread.into(),
                        request_id: approval.id.clone(),
                        at: observed_at(),
                        tool: tool_label(&approval.summary),
                        kind: approval.kind.into(),
                    })
            });
            tracing::info!(id = %approval.id, summary = %approval.summary, "a Codex approval is waiting");
            let opened = hosted
                .clone()
                .filter(|_| !pending.contains_key(&approval.id));
            pending.insert(
                approval.id.clone(),
                Pending {
                    approval: approval.clone(),
                    hosted,
                    answerer: Answerer::Codex {
                        rpc_id,
                        writer: writer.clone(),
                    },
                },
            );
            // Queue the opening before an IPC answer can remove this request.
            if let (Some(prompt), Some(observer)) = (opened, &self.hosted) {
                let _ = observer.send(CodexApprovalSignal::Opened(prompt));
            }
            drop(pending);
            self.publish(WatchEvent::ApprovalRequested(Box::new(approval)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_parse_and_decisions_match_the_schema() {
        let msg = json!({"id": 7, "method": "item/commandExecution/requestApproval", "params": {
            "threadId": "t1", "turnId": "u", "itemId": "i", "startedAtMs": 1,
            "command": "cargo test", "cwd": "/w", "reason": null}});
        let (id, a) = parse_request("t1", &msg).unwrap();
        assert_eq!(id, json!(7));
        assert_eq!(a.id, "t1:7");
        assert_eq!(a.summary, "run: cargo test");
        assert_eq!(a.reason, None);
        assert_eq!(
            decision_value(a.kind, Decision::Deny),
            json!({"decision": "decline"})
        );

        let msg = json!({"id": "r-1", "method": "applyPatchApproval", "params": {
            "conversationId": "t1", "callId": "c",
            "fileChanges": {"src/a.rs": {}, "src/b.rs": {}}}});
        let (_, a) = parse_request("t1", &msg).unwrap();
        assert_eq!(a.id, "t1:r-1");
        assert_eq!(a.summary, "apply a patch to 2 files");
        assert_eq!(
            decision_value(a.kind, Decision::Deny)["decision"]["denied"]["rejection"],
            "denied from the Senate desktop app"
        );
        assert_eq!(
            decision_value(a.kind, Decision::AllowForSession),
            json!({"decision": "approved_for_session"})
        );
        let msg = json!({"id": 1, "method": "execCommandApproval", "params": {
            "conversationId": "t1", "callId": "c", "command": ["git", "push"], "cwd": "/w",
            "parsedCmd": []}});
        assert_eq!(
            parse_request("t1", &msg).unwrap().1.command.as_deref(),
            Some("git push")
        );

        let other = json!({"id": 2, "method": "item/tool/requestUserInput", "params": {}});
        assert!(parse_request("t1", &other).is_none());
        let notification = json!({"method": "turn/started", "params": {}});
        assert!(parse_request("t1", &notification).is_none());
    }
}

#[cfg(test)]
#[tokio::test]
async fn acp_relay_fences_duplicates_stale_sockets_and_unsupported_grants() {
    use agentamer::acp::ToolKind;
    use std::sync::atomic::{AtomicBool, Ordering};
    let current = Arc::new(AtomicBool::new(true));
    let relay = Relay::new(
        Transport::Unix("unused".into()),
        (Duration::ZERO, Duration::ZERO),
        broadcast::channel(4).0,
    );
    let open = |kind| {
        let live = current.clone();
        relay.acp_opened(
            "acp:x",
            3,
            1,
            "new".into(),
            AcpRequest {
                kind,
                decisions: vec![Decision::Allow],
                current: Box::new(move || live.load(Ordering::SeqCst)),
            },
        )
    };
    assert!(open(ToolKind::Edit).is_ok());
    assert!(open(ToolKind::Execute).is_err());
    relay.acp_closed("acp:x", 3, 1, std::path::Path::new("old"));
    assert!(
        relay
            .answer("acp:x:acp-1-3", Decision::AllowForSession)
            .await
            .is_err()
    );
    assert_eq!(relay.list().len(), 1);
    current.store(false, Ordering::SeqCst);
    assert!(relay.list().is_empty());
}
