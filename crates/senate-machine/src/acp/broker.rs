//! Unified Senate approval broker for interactive and hosted ACP sessions.
//!
//! Bridges Agentamer's 3-layer host-service authorization (`Config::authorize_host`,
//! [`HostRequest`], [`HostAction`], [`HostDecision`]) and agent permission requests
//! (`AcpEvent::PermissionRequested`) into Senate's existing local TUI and remote
//! daemon approval routing (`Request::AcpPermission`, `RemoteAnswer`).
//!
//! Invariants enforced here:
//! - `PermissionMode::ReadOnly` never enables `write_files` or `terminal`, and its
//!   host authorizer unconditionally denies `HostAction::Write`, `HostAction::Terminal`,
//!   and any unknown `#[non_exhaustive]` `HostAction` variant.
//! - Host approval IDs are allocated from [`HOST_APPROVAL_ID_BASE`] (`high bit set`),
//!   disjoint from `agentamer::acp`'s agent permission IDs (`1..`).
//! - Every pending host approval is bound to `(session_id, incarnation, connection_id,
//!   native_session_id, turn, operation_id, workspace)` and validated at resolution time.
//! - Only single-use options (`AllowOnce` `"allow"` and `RejectOnce` `"reject"`) are
//!   offered for host operations; persistent grants are never offered or cached.
//! - Sensitive file contents and secret environment values are never copied into IPC
//!   payloads, daemon notifications, or `raw_input` summaries.
//! - Dropping an `authorize_host` future (timeout, turn cancel, turn end, disconnect)
//!   fires [`CancelOnDrop`], immediately closing the pending approval in both the
//!   daemon and the local TUI.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use agentamer::acp::{
    Config, HostAction, HostDecision, HostRequest, PermissionMode, PermissionOption,
    PermissionOptionKind, PermissionOutcome, PermissionRequest, Resolver, ToolCall, ToolKind,
    ToolStatus,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

/// Disjoint ID space for host-service approvals (`fs/write_text_file`, `terminal/create`).
pub const HOST_APPROVAL_ID_BASE: u64 = 1 << 63;

static NEXT_HOST_APPROVAL: AtomicU64 = AtomicU64::new(HOST_APPROVAL_ID_BASE);

pub fn is_host_approval_id(id: u64) -> bool {
    id >= HOST_APPROVAL_ID_BASE
}

/// Configure Layer-2 host capabilities on `config` for `mode`.
pub fn configure_host_capabilities(config: &mut Config, mode: PermissionMode) {
    match mode {
        PermissionMode::ReadOnly => {
            config.read_files = true;
            config.write_files = false;
            config.terminal = false;
        }
        PermissionMode::Ask | PermissionMode::AutoEdits | PermissionMode::AllowAll => {
            config.read_files = true;
            config.write_files = cfg!(unix);
            config.terminal = true;
        }
    }
}

/// Guard ensuring no configuration combination can enable host writes or terminals
/// when `mode == PermissionMode::ReadOnly`.
pub fn enforce_readonly_invariants(
    config: &mut Config,
    mode: PermissionMode,
) -> anyhow::Result<()> {
    if mode == PermissionMode::ReadOnly && (config.write_files || config.terminal) {
        config.write_files = false;
        config.terminal = false;
        anyhow::bail!(
            "ReadOnly ACP session invariant violated: host writes and terminals must remain disabled"
        );
    }
    Ok(())
}

/// Internal lifecycle messages from `Config::authorize_host` futures to `acp::run`.
pub enum HostApprovalEvent {
    Requested {
        id: u64,
        request: HostRequest,
        reply: oneshot::Sender<HostDecision>,
    },
    Abandoned {
        id: u64,
        connection_id: u64,
        operation_id: u64,
        turn: u64,
    },
}

struct CancelOnDrop {
    active: bool,
    id: u64,
    connection_id: u64,
    operation_id: u64,
    turn: u64,
    tx: mpsc::UnboundedSender<HostApprovalEvent>,
}

impl CancelOnDrop {
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.active {
            let _ = self.tx.send(HostApprovalEvent::Abandoned {
                id: self.id,
                connection_id: self.connection_id,
                operation_id: self.operation_id,
                turn: self.turn,
            });
        }
    }
}

/// Synchronous pre-check for `HostRequest` before deciding whether human approval
/// through the Senate broker is needed (`None` means ask the broker).
pub fn evaluate_host_request(
    mode: PermissionMode,
    canonical_cwd: &Path,
    workspace: &Path,
    action: &HostAction,
) -> Option<HostDecision> {
    if workspace != canonical_cwd {
        return Some(HostDecision::Deny);
    }
    let confined = |path: &Path| {
        path.starts_with(canonical_cwd)
            && !path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
    };
    match action {
        HostAction::Read { path, .. } => {
            if confined(path) {
                Some(HostDecision::Allow)
            } else {
                Some(HostDecision::Deny)
            }
        }
        HostAction::Write { path, .. } => {
            if mode == PermissionMode::ReadOnly || !confined(path) {
                return Some(HostDecision::Deny);
            }
            match mode {
                PermissionMode::AutoEdits | PermissionMode::AllowAll => Some(HostDecision::Allow),
                PermissionMode::Ask => None,
                PermissionMode::ReadOnly => Some(HostDecision::Deny),
            }
        }
        HostAction::Terminal { cwd, .. } => {
            if mode == PermissionMode::ReadOnly || !confined(cwd) {
                return Some(HostDecision::Deny);
            }
            match mode {
                PermissionMode::AllowAll => Some(HostDecision::Allow),
                PermissionMode::Ask | PermissionMode::AutoEdits => None,
                PermissionMode::ReadOnly => Some(HostDecision::Deny),
            }
        }
        _ => Some(HostDecision::Deny),
    }
}

/// Install Senate's Layer-3 per-operation host authorizer onto `config`.
pub fn install_host_authorizer(
    config: &mut Config,
    mode: PermissionMode,
    canonical_cwd: PathBuf,
    tx: mpsc::UnboundedSender<HostApprovalEvent>,
) {
    config.authorize_host(move |request| {
        let canonical_cwd = canonical_cwd.clone();
        let tx = tx.clone();
        async move {
            if let Some(decision) =
                evaluate_host_request(mode, &canonical_cwd, &request.workspace, &request.action)
            {
                return decision;
            }
            let id = NEXT_HOST_APPROVAL.fetch_add(1, Ordering::Relaxed);
            let connection_id = request.connection_id;
            let operation_id = request.operation_id;
            let turn = request.turn;
            let (reply, rx) = oneshot::channel();
            if tx
                .send(HostApprovalEvent::Requested { id, request, reply })
                .is_err()
            {
                return HostDecision::Deny;
            }
            let mut guard = CancelOnDrop {
                active: true,
                id,
                connection_id,
                operation_id,
                turn,
                tx,
            };
            let decision = rx.await.unwrap_or(HostDecision::Deny);
            guard.disarm();
            decision
        }
    });
}

pub struct OpenedHostApproval {
    pub id: u64,
    pub ui_request: PermissionRequest,
    pub ipc_summary: String,
    pub ipc_kind: ToolKind,
    pub ipc_input: Option<Value>,
}

pub struct SettledHostApproval {
    pub id: u64,
    pub ui_request: PermissionRequest,
    pub outcome: PermissionOutcome,
    pub resolver: Resolver,
    pub accepted: bool,
}

/// Live state is sampled again for each answer. The oneshot belongs to
/// exactly one Agentamer connection and validated operation.
#[derive(Clone, Copy)]
pub struct Scope<'a> {
    pub session_id: &'a str,
    pub incarnation: u64,
    pub native: Option<&'a str>,
    pub turn: Option<u64>,
    pub workspace: &'a Path,
}

struct PendingHostApproval {
    session_id: String,
    incarnation: u64,
    connection_id: u64,
    native_session_id: String,
    turn: u64,
    operation_id: u64,
    workspace: PathBuf,
    ui_request: PermissionRequest,
    reply: oneshot::Sender<HostDecision>,
}

struct PendingAgentPermission {
    turn: Option<u64>,
    request: PermissionRequest,
}

#[derive(Default)]
pub struct ApprovalBroker {
    host_waiting: BTreeMap<u64, PendingHostApproval>,
    agent_waiting: BTreeMap<u64, PendingAgentPermission>,
}

fn single_use_options() -> Vec<PermissionOption> {
    vec![
        PermissionOption {
            option_id: "allow".into(),
            name: "Allow once".into(),
            kind: PermissionOptionKind::AllowOnce,
        },
        PermissionOption {
            option_id: "reject".into(),
            name: "Reject".into(),
            kind: PermissionOptionKind::RejectOnce,
        },
    ]
}

fn redacted_projection(
    request: &HostRequest,
) -> Option<(PermissionRequest, String, ToolKind, Option<Value>)> {
    match &request.action {
        HostAction::Write { path, content } => {
            let rel = path
                .strip_prefix(&request.workspace)
                .unwrap_or(path)
                .display()
                .to_string();
            let bytes = content.len();
            let ipc_input = Some(json!({
                "path": rel,
                "bytes": bytes,
            }));
            let title = format!("Write {rel:?} ({bytes} bytes)");
            let ipc_summary = crate::host_approval::tool_label(&format!("Write {rel}"));
            let ui_request = PermissionRequest {
                tool_call: ToolCall {
                    id: format!("host-write-{}", request.operation_id),
                    title,
                    kind: ToolKind::Edit,
                    status: ToolStatus::Pending,
                    content: Vec::new(),
                    locations: vec![(rel, None)],
                    raw_input: ipc_input.clone(),
                    raw_output: None,
                },
                options: single_use_options(),
            };
            Some((ui_request, ipc_summary, ToolKind::Edit, ipc_input))
        }
        HostAction::Terminal {
            command,
            args,
            cwd,
            env,
            output_byte_limit: _,
        } => {
            // Only the local terminal shows literal arguments. Environment
            // values and command arguments must not travel in notifications.
            let title = format!("Run {command:?} {args:?} in {cwd:?} ({} env)", env.len());
            let ipc_summary = crate::host_approval::tool_label(&format!(
                "Run {command} ({} args, {} env)",
                args.len(),
                env.len()
            ));
            let ipc_input = Some(json!({
                "command": command,
                "argument_count": args.len(),
                "environment_count": env.len(),
                "cwd": cwd,
            }));
            let ui_request = PermissionRequest {
                tool_call: ToolCall {
                    id: format!("host-term-{}", request.operation_id),
                    title,
                    kind: ToolKind::Execute,
                    status: ToolStatus::Pending,
                    content: Vec::new(),
                    locations: Vec::new(),
                    raw_input: ipc_input.clone(),
                    raw_output: None,
                },
                options: single_use_options(),
            };
            Some((ui_request, ipc_summary, ToolKind::Execute, ipc_input))
        }
        _ => None,
    }
}

impl ApprovalBroker {
    pub fn record_agent_requested(
        &mut self,
        id: u64,
        turn: Option<u64>,
        request: PermissionRequest,
    ) {
        self.agent_waiting
            .insert(id, PendingAgentPermission { turn, request });
    }

    pub fn remove_agent(&mut self, id: u64) -> Option<PermissionRequest> {
        self.agent_waiting.remove(&id).map(|entry| entry.request)
    }

    pub fn agent_request(&self, id: u64, active_turn: Option<u64>) -> Option<&PermissionRequest> {
        let entry = self.agent_waiting.get(&id)?;
        if entry.turn.is_some() && entry.turn != active_turn {
            return None;
        }
        Some(&entry.request)
    }

    pub fn record_host_requested(
        &mut self,
        id: u64,
        request: HostRequest,
        reply: oneshot::Sender<HostDecision>,
        registered: bool,
        scope: Scope<'_>,
    ) -> Option<OpenedHostApproval> {
        if !registered
            || reply.is_closed()
            || request.workspace != scope.workspace
            || scope.native != Some(request.session_id.as_str())
            || scope.turn != Some(request.turn)
        {
            let _ = reply.send(HostDecision::Deny);
            return None;
        }
        let Some((ui_request, ipc_summary, ipc_kind, ipc_input)) = redacted_projection(&request)
        else {
            let _ = reply.send(HostDecision::Deny);
            return None;
        };
        self.host_waiting.insert(
            id,
            PendingHostApproval {
                session_id: scope.session_id.to_owned(),
                incarnation: scope.incarnation,
                connection_id: request.connection_id,
                native_session_id: request.session_id,
                turn: request.turn,
                operation_id: request.operation_id,
                workspace: request.workspace,
                ui_request: ui_request.clone(),
                reply,
            },
        );
        Some(OpenedHostApproval {
            id,
            ui_request,
            ipc_summary,
            ipc_kind,
            ipc_input,
        })
    }

    pub fn abandon_host(
        &mut self,
        id: u64,
        connection_id: u64,
        operation_id: u64,
        turn: u64,
    ) -> Option<SettledHostApproval> {
        let matches = self.host_waiting.get(&id).is_some_and(|entry| {
            entry.connection_id == connection_id
                && entry.operation_id == operation_id
                && entry.turn == turn
        });
        if !matches {
            return None;
        }
        let entry = self.host_waiting.remove(&id)?;
        Some(SettledHostApproval {
            id,
            ui_request: entry.ui_request,
            outcome: PermissionOutcome::Cancelled,
            resolver: Resolver::TurnCancelled,
            accepted: false,
        })
    }

    pub fn cancel_host_for_turn(&mut self, turn: u64) -> Vec<SettledHostApproval> {
        let ids: Vec<u64> = self
            .host_waiting
            .iter()
            .filter_map(|(id, entry)| (entry.turn == turn).then_some(*id))
            .collect();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(entry) = self.host_waiting.remove(&id) {
                let _ = entry.reply.send(HostDecision::Deny);
                out.push(SettledHostApproval {
                    id,
                    ui_request: entry.ui_request,
                    outcome: PermissionOutcome::Cancelled,
                    resolver: Resolver::TurnCancelled,
                    accepted: false,
                });
            }
        }
        out
    }

    pub fn resolve_host(
        &mut self,
        id: u64,
        outcome: PermissionOutcome,
        resolver: Resolver,
        scope: Scope<'_>,
    ) -> Option<SettledHostApproval> {
        let entry = self.host_waiting.get(&id)?;
        let context_valid = entry.session_id == scope.session_id
            && entry.incarnation == scope.incarnation
            && Some(entry.native_session_id.as_str()) == scope.native
            && Some(entry.turn) == scope.turn
            && entry.workspace == scope.workspace;
        if !context_valid {
            return None;
        }
        if entry.reply.is_closed() {
            let entry = self.host_waiting.remove(&id)?;
            return Some(SettledHostApproval {
                id,
                ui_request: entry.ui_request,
                outcome: PermissionOutcome::Cancelled,
                resolver: Resolver::TurnCancelled,
                accepted: false,
            });
        }
        if !entry.ui_request.allows(&outcome) {
            return None;
        }
        let entry = self.host_waiting.remove(&id)?;
        let decision = match &outcome {
            PermissionOutcome::Selected { option_id } if option_id == "allow" => {
                HostDecision::Allow
            }
            _ => HostDecision::Deny,
        };
        if entry.reply.send(decision).is_err() {
            return Some(SettledHostApproval {
                id,
                ui_request: entry.ui_request,
                outcome: PermissionOutcome::Cancelled,
                resolver: Resolver::TurnCancelled,
                accepted: false,
            });
        }
        Some(SettledHostApproval {
            id,
            ui_request: entry.ui_request,
            outcome,
            resolver,
            accepted: true,
        })
    }

    pub fn host_ui_request(&self, id: u64) -> Option<&PermissionRequest> {
        self.host_waiting.get(&id).map(|entry| &entry.ui_request)
    }

    pub fn open_ids(&self) -> Vec<u64> {
        self.agent_waiting
            .keys()
            .chain(self.host_waiting.keys())
            .copied()
            .collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use agentamer::acp::{AcpEvent, PromptOrigin, SessionStart, fake, start};
    use std::time::Duration;

    #[test]
    fn each_mode_authorizes_only_its_confined_operations() {
        use HostDecision::*;
        use PermissionMode::*;
        let root = Path::new("/work");
        for (mode, write, terminal) in [
            (ReadOnly, Some(Deny), Some(Deny)),
            (Ask, None, None),
            (AutoEdits, Some(Allow), None),
            (AllowAll, Some(Allow), Some(Allow)),
        ] {
            let mut config = Config::new(root.into());
            configure_host_capabilities(&mut config, mode);
            assert!(config.read_files);
            assert_eq!(config.write_files, cfg!(unix) && mode != ReadOnly);
            assert_eq!(config.terminal, mode != ReadOnly);
            for path in [
                "/work/file",
                "/work/../secret",
                "/workspace/file",
                "relative",
            ] {
                let valid = path == "/work/file";
                for (action, expected) in [
                    (
                        HostAction::Read {
                            path: path.into(),
                            line: 1,
                            limit: None,
                        },
                        Some(Allow),
                    ),
                    (
                        HostAction::Write {
                            path: path.into(),
                            content: "private".into(),
                        },
                        write,
                    ),
                    (
                        HostAction::Terminal {
                            command: "echo".into(),
                            args: vec![],
                            cwd: path.into(),
                            env: vec![],
                            output_byte_limit: 1,
                        },
                        terminal,
                    ),
                ] {
                    assert_eq!(
                        evaluate_host_request(mode, root, root, &action),
                        if valid { expected } else { Some(Deny) }
                    );
                    assert_eq!(
                        evaluate_host_request(mode, root, Path::new("/elsewhere"), &action),
                        Some(Deny)
                    );
                }
            }
        }
    }

    #[test]
    fn readonly_invariants_reject_writes_and_terminals() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let mut cfg = Config::new(cwd);
        configure_host_capabilities(&mut cfg, PermissionMode::ReadOnly);
        assert!(cfg.read_files);
        assert!(!cfg.write_files);
        assert!(!cfg.terminal);
        assert!(enforce_readonly_invariants(&mut cfg, PermissionMode::ReadOnly).is_ok());

        cfg.write_files = true;
        assert!(enforce_readonly_invariants(&mut cfg, PermissionMode::ReadOnly).is_err());
        assert!(!cfg.write_files);

        cfg.terminal = true;
        assert!(enforce_readonly_invariants(&mut cfg, PermissionMode::ReadOnly).is_err());
        assert!(!cfg.terminal);
    }

    #[tokio::test]
    async fn readonly_session_never_advertises_or_executes_writes_or_terminals() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        std::fs::write(cwd.join("existing.txt"), "hello\n").unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut cfg = Config::new(cwd.clone());
        cfg.policy = agentamer::acp::Policy::new(PermissionMode::ReadOnly);
        configure_host_capabilities(&mut cfg, PermissionMode::ReadOnly);
        enforce_readonly_invariants(&mut cfg, PermissionMode::ReadOnly).unwrap();
        install_host_authorizer(&mut cfg, PermissionMode::ReadOnly, cwd.clone(), tx);

        let (client, server) = tokio::io::duplex(65536);
        let (sr, sw) = tokio::io::split(server);
        let peer = tokio::spawn(fake::serve(sr, sw, fake::FakeOptions::default()));
        let (cr, cw) = tokio::io::split(client);
        let mut app = start(cr, cw, cfg, None);
        assert!(matches!(app.events.recv().await, Some(AcpEvent::Ready(_))));

        // Write attempt in ReadOnly must be refused at protocol capability gate without hitting broker.
        app.handle
            .prompt("files blocked.txt".into(), PromptOrigin::Person)
            .await
            .unwrap();
        let mut reply = String::new();
        while let Some(ev) = app.events.recv().await {
            match ev {
                AcpEvent::AgentMessage { text } => reply.push_str(&text),
                AcpEvent::TurnEnded { .. } => break,
                _ => {}
            }
        }
        assert!(reply.contains("write refused"), "{reply}");
        assert!(!cwd.join("blocked.txt").exists());
        assert!(
            rx.try_recv().is_err(),
            "ReadOnly write must never even reach broker"
        );

        // Terminal attempt in ReadOnly must also be refused.
        app.handle
            .prompt("run echo nope".into(), PromptOrigin::Person)
            .await
            .unwrap();
        reply.clear();
        while let Some(ev) = app.events.recv().await {
            match ev {
                AcpEvent::AgentMessage { text } => reply.push_str(&text),
                AcpEvent::TurnEnded { .. } => break,
                _ => {}
            }
        }
        assert!(reply.contains("run refused"), "{reply}");
        assert!(
            rx.try_recv().is_err(),
            "ReadOnly terminal must never reach broker"
        );

        app.shutdown().await.unwrap();
        let _ = peer.await;
    }

    #[tokio::test]
    async fn broker_redacts_secrets_enforces_single_resolution_and_cleans_up_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut cfg = Config::new(cwd.clone());
        cfg.session = SessionStart::New;
        cfg.authorization_timeout = Duration::from_secs(30);
        configure_host_capabilities(&mut cfg, PermissionMode::Ask);
        install_host_authorizer(&mut cfg, PermissionMode::Ask, cwd.clone(), tx);

        let (client, server) = tokio::io::duplex(65536);
        let (sr, sw) = tokio::io::split(server);
        let peer = tokio::spawn(fake::serve(sr, sw, fake::FakeOptions::default()));
        let (cr, cw) = tokio::io::split(client);
        let mut app = start(cr, cw, cfg, None);
        let Some(AcpEvent::Ready(info)) = app.events.recv().await else {
            panic!("expected Ready");
        };

        let mut broker = ApprovalBroker::default();
        let current = |turn| Scope {
            session_id: "acp:s1",
            incarnation: 1,
            native: Some(&info.session_id),
            turn: Some(turn),
            workspace: &cwd,
        };

        // 1. First write request expires -> CancelOnDrop emits Abandoned and late resolution fails.
        let turn1 = app
            .handle
            .prompt("files secret.txt".into(), PromptOrigin::Person)
            .await
            .unwrap();
        let Some(HostApprovalEvent::Requested { id, request, reply }) = rx.recv().await else {
            panic!("expected host write request");
        };
        assert!(is_host_approval_id(id));
        let opened = broker
            .record_host_requested(id, request, reply, true, current(turn1))
            .unwrap();
        // IPC input must NEVER contain the file contents ("written by fake-acp").
        let serialized_ipc = serde_json::to_string(&opened.ipc_input).unwrap();
        assert!(
            !serialized_ipc.contains("written by fake-acp"),
            "{serialized_ipc}"
        );
        assert_eq!(
            opened.ipc_input,
            Some(json!({"path": "secret.txt", "bytes": 20}))
        );
        // Single-use options only (no AllowAlways).
        assert!(
            opened
                .ui_request
                .options
                .iter()
                .all(|o| o.kind != PermissionOptionKind::AllowAlways)
        );

        // Advance only after the broker has actually received the request.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::time::resume();
        let Some(HostApprovalEvent::Abandoned {
            id: abandoned_id,
            connection_id,
            operation_id,
            turn,
        }) = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
        else {
            panic!("expected Abandoned event after timeout");
        };
        assert_eq!(abandoned_id, id);
        // Even BEFORE calling abandon_host, a late answer sees reply.is_closed() and is rejected!
        let late = broker
            .resolve_host(
                id,
                PermissionOutcome::Selected {
                    option_id: "allow".into(),
                },
                Resolver::Local,
                current(turn1),
            )
            .unwrap();
        assert!(!late.accepted);
        assert_eq!(late.outcome, PermissionOutcome::Cancelled);
        assert!(
            broker
                .abandon_host(id, connection_id, operation_id, turn)
                .is_none()
        );

        while let Some(ev) = app.events.recv().await {
            if matches!(ev, AcpEvent::TurnEnded { .. }) {
                break;
            }
        }
        assert!(!cwd.join("secret.txt").exists());

        // 2. Second write request: first answer wins, duplicate and wrong-session answers fail.
        let turn2 = app
            .handle
            .prompt("files approved.txt".into(), PromptOrigin::Person)
            .await
            .unwrap();
        let Some(HostApprovalEvent::Requested {
            id: id2,
            request: req2,
            reply: reply2,
        }) = rx.recv().await
        else {
            panic!("expected second host write request");
        };
        broker
            .record_host_requested(id2, req2, reply2, true, current(turn2))
            .unwrap();

        // Wrong session_id -> None.
        assert!(
            broker
                .resolve_host(
                    id2,
                    PermissionOutcome::Selected {
                        option_id: "allow".into()
                    },
                    Resolver::Local,
                    Scope {
                        session_id: "acp:other",
                        ..current(turn2)
                    },
                )
                .is_none()
        );
        // Wrong turn -> None.
        assert!(
            broker
                .resolve_host(
                    id2,
                    PermissionOutcome::Selected {
                        option_id: "allow".into()
                    },
                    Resolver::Local,
                    current(turn1),
                )
                .is_none()
        );
        for scope in [
            Scope {
                incarnation: 2,
                ..current(turn2)
            },
            Scope {
                native: Some("replacement"),
                ..current(turn2)
            },
            Scope {
                workspace: Path::new("/different"),
                ..current(turn2)
            },
        ] {
            assert!(
                broker
                    .resolve_host(id2, PermissionOutcome::Cancelled, Resolver::Local, scope)
                    .is_none()
            );
        }
        // Valid resolution succeeds once.
        let settled = broker
            .resolve_host(
                id2,
                PermissionOutcome::Selected {
                    option_id: "allow".into(),
                },
                Resolver::Remote {
                    actor: Some("alice".into()),
                },
                current(turn2),
            )
            .unwrap();
        assert!(settled.accepted);
        // Duplicate resolution returns None.
        assert!(
            broker
                .resolve_host(
                    id2,
                    PermissionOutcome::Selected {
                        option_id: "reject".into()
                    },
                    Resolver::Local,
                    current(turn2),
                )
                .is_none()
        );

        while let Some(ev) = app.events.recv().await {
            if matches!(ev, AcpEvent::TurnEnded { .. }) {
                break;
            }
        }
        assert_eq!(
            std::fs::read_to_string(cwd.join("approved.txt")).unwrap(),
            "written by fake-acp\n"
        );

        app.shutdown().await.unwrap();
        let _ = peer.await;
    }
}
