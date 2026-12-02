//! The session state machine: one ACP connection, opened with `initialize`
//! and `session/new` (or `session/load`), then driven by [`AcpCommand`]s
//! while it reports [`AcpEvent`]s. It never touches a terminal.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context as _;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};

use crate::fs::Workspace;
use crate::permission::{Policy, Verdict};
use crate::protocol::{
    AcpCommand, AcpEvent, ConfigOption, Modes, NoticeLevel, PROTOCOL_VERSION, PermissionOutcome,
    PermissionRequest, PromptOrigin, PromptRefused, Resolver, SessionInfo, StopReason, ToolCall,
    parse_config_options, parse_update,
};
use crate::rpc::{self, Incoming, Outgoing, RpcError};
use crate::terminal::Terminals;

/// How long `initialize` and `session/new|load` may take (an agent may
/// download a model catalog or replay a long history).
pub const SETUP_TIMEOUT: Duration = Duration::from_secs(120);

/// How the session starts.
#[derive(Debug, Clone)]
pub struct Config {
    pub cwd: PathBuf,
    /// `mcpServers` for `session/new|load`, already in ACP's shape.
    pub mcp_servers: Vec<Value>,
    pub policy: Policy,
    /// Resume this agent session with `session/load` when the agent can.
    pub resume: Option<String>,
    pub client_name: String,
    pub client_version: String,
}

/// The front ends' side of a running session.
#[derive(Debug, Clone)]
pub struct AcpHandle {
    commands: mpsc::UnboundedSender<AcpCommand>,
}

impl AcpHandle {
    pub fn send(&self, command: AcpCommand) -> bool {
        self.commands.send(command).is_ok()
    }

    /// Start a turn and learn whether it started.
    pub async fn prompt(&self, text: String, origin: PromptOrigin) -> Result<u64, PromptRefused> {
        let (reply, answer) = oneshot::channel();
        if !self.send(AcpCommand::Prompt {
            text,
            origin,
            reply: Some(reply),
        }) {
            return Err(PromptRefused::Closed);
        }
        answer.await.unwrap_or(Err(PromptRefused::Closed))
    }

    /// Answer a permission request; `false` when it no longer waits.
    pub async fn resolve(&self, id: u64, outcome: PermissionOutcome, resolver: Resolver) -> bool {
        let (reply, answer) = oneshot::channel();
        self.send(AcpCommand::ResolvePermission {
            id,
            outcome,
            resolver,
            reply: Some(reply),
        }) && answer.await.unwrap_or(false)
    }
}

/// A running agent process and its session.
pub struct Spawned {
    pub handle: AcpHandle,
    pub events: mpsc::UnboundedReceiver<AcpEvent>,
    pub task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

/// Start `command` as an ACP agent on stdio and open its session.
pub fn spawn(command: &[OsString], config: Config) -> anyhow::Result<Spawned> {
    let (program, args) = command
        .split_first()
        .context("supply the ACP agent's command")?;
    let mut child = Command::new(program)
        .args(args)
        .current_dir(&config.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("start the ACP agent {}", program.to_string_lossy()))?;
    let stdin = child.stdin.take().context("missing ACP input pipe")?;
    let stdout = child.stdout.take().context("missing ACP output pipe")?;
    Ok(start(stdout, stdin, config, Some(child)))
}

/// Run a session over any transport (an in-memory pipe in tests).
pub fn start<R, W>(reader: R, writer: W, config: Config, child: Option<Child>) -> Spawned
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out, incoming) = rpc::connect(reader, writer);
    let (commands, received) = mpsc::unbounded_channel();
    let (events, events_out) = mpsc::unbounded_channel();
    let mut engine = Engine {
        out,
        incoming,
        events,
        workspace: Workspace::new(&config.cwd),
        terminals: Terminals::default(),
        config,
        next_id: 1,
        session_id: String::new(),
        calls: HashMap::new(),
        pending: HashMap::new(),
        permissions: HashMap::new(),
        next_permission: 1,
        turn: None,
        turns: 0,
        tool_calls: HashMap::new(),
        modes: None,
        config_options: Vec::new(),
        _child: child,
    };
    let task = tokio::spawn(async move {
        let result = engine.run(received).await;
        engine.terminals.release_all();
        let _ = engine.events.send(AcpEvent::Closed {
            error: result.as_ref().err().map(|error| format!("{error:#}")),
        });
        result
    });
    Spawned {
        handle: AcpHandle { commands },
        events: events_out,
        task,
    }
}

/// What a request this client sent was for.
enum Call {
    Prompt { turn: u64 },
    SetMode { mode_id: String },
    SetConfig,
}

struct Waiting {
    rpc_id: Value,
    request: PermissionRequest,
}

struct Engine {
    out: Outgoing,
    incoming: mpsc::UnboundedReceiver<anyhow::Result<Incoming>>,
    events: mpsc::UnboundedSender<AcpEvent>,
    workspace: Workspace,
    terminals: Terminals,
    config: Config,
    next_id: u64,
    session_id: String,
    calls: HashMap<u64, Call>,
    /// Setup calls answered while waiting for another.
    pending: HashMap<u64, Result<Value, RpcError>>,
    permissions: HashMap<u64, Waiting>,
    next_permission: u64,
    /// The running turn: its number and the RPC ID of its `session/prompt`.
    turn: Option<(u64, u64)>,
    turns: u64,
    tool_calls: HashMap<String, ToolCall>,
    modes: Option<Modes>,
    config_options: Vec<ConfigOption>,
    _child: Option<Child>,
}

impl Engine {
    fn emit(&self, event: AcpEvent) {
        let _ = self.events.send(event);
    }

    fn notice(&self, level: NoticeLevel, text: impl Into<String>) {
        self.emit(AcpEvent::Notice {
            level,
            text: text.into(),
        });
    }

    fn send(&mut self, method: &str, params: Value) -> anyhow::Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.out.request(id, method, params)?;
        Ok(id)
    }

    /// Send a request and serve the agent until its answer comes.
    async fn call(&mut self, method: &str, params: Value) -> anyhow::Result<Value> {
        let id = self.send(method, params)?;
        tokio::time::timeout(SETUP_TIMEOUT, async {
            loop {
                if let Some(result) = self.pending.remove(&id) {
                    return result.map_err(|error| anyhow::anyhow!("{method} failed: {error}"));
                }
                let message = self
                    .incoming
                    .recv()
                    .await
                    .with_context(|| format!("the ACP agent exited during {method}"))??;
                self.on_incoming(message).await?;
            }
        })
        .await
        .with_context(|| format!("the ACP agent did not answer {method} in time"))?
    }

    async fn open(&mut self) -> anyhow::Result<()> {
        let init = self
            .call(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "clientCapabilities": {
                        "fs": {"readTextFile": true, "writeTextFile": true},
                        "terminal": true,
                    },
                    "clientInfo": {
                        "name": self.config.client_name,
                        "version": self.config.client_version,
                    },
                }),
            )
            .await?;
        anyhow::ensure!(
            init.get("protocolVersion").and_then(Value::as_u64) == Some(PROTOCOL_VERSION),
            "the ACP agent did not agree to protocol version {PROTOCOL_VERSION} (it offered {})",
            init.get("protocolVersion").unwrap_or(&Value::Null)
        );
        let load_session = init
            .pointer("/agentCapabilities/loadSession")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let info = |key: &str| {
            init.pointer(&format!("/agentInfo/{key}"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let (agent_name, agent_version) = (info("title").or_else(|| info("name")), info("version"));
        let mut loaded = false;
        let mut opened = None;
        if let Some(resume) = self.config.resume.clone().filter(|_| load_session) {
            self.emit(AcpEvent::Replaying);
            // The agent replays the conversation as updates before it answers.
            self.session_id = resume.clone();
            match self
                .call(
                    "session/load",
                    json!({
                        "sessionId": resume,
                        "cwd": self.config.cwd,
                        "mcpServers": self.config.mcp_servers,
                    }),
                )
                .await
            {
                Ok(result) => {
                    loaded = true;
                    opened = Some(result);
                }
                Err(error) => {
                    self.session_id.clear();
                    self.notice(
                        NoticeLevel::Warning,
                        format!(
                            "could not load the earlier session; starting a new one ({error:#})"
                        ),
                    );
                }
            }
        }
        let result = match opened {
            Some(result) => result,
            None => {
                let result = self
                    .call(
                        "session/new",
                        json!({
                            "cwd": self.config.cwd,
                            "mcpServers": self.config.mcp_servers,
                        }),
                    )
                    .await?;
                self.session_id = result
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .context("the ACP agent returned no session ID")?
                    .to_owned();
                result
            }
        };
        if let Some(modes) = result
            .get("modes")
            .filter(|modes| !modes.is_null())
            .and_then(|modes| serde_json::from_value(modes.clone()).ok())
        {
            self.modes = Some(modes);
        }
        if let Some(options) = result.get("configOptions") {
            self.config_options = parse_config_options(options);
        }
        self.emit(AcpEvent::Ready(SessionInfo {
            session_id: self.session_id.clone(),
            loaded,
            load_session,
            agent_name,
            agent_version,
            modes: self.modes.clone(),
            config_options: self.config_options.clone(),
        }));
        Ok(())
    }

    async fn run(
        &mut self,
        mut commands: mpsc::UnboundedReceiver<AcpCommand>,
    ) -> anyhow::Result<()> {
        self.open().await?;
        loop {
            tokio::select! {
                command = commands.recv() => {
                    let Some(command) = command else { return Ok(()) };
                    if !self.on_command(command)? {
                        return Ok(());
                    }
                }
                message = self.incoming.recv() => {
                    let Some(message) = message else {
                        anyhow::bail!("the ACP agent closed its connection");
                    };
                    self.on_incoming(message?).await?;
                }
            }
        }
    }

    /// `false` to stop.
    fn on_command(&mut self, command: AcpCommand) -> anyhow::Result<bool> {
        match command {
            AcpCommand::Prompt {
                text,
                origin,
                reply,
            } => {
                let answer = if self.turn.is_some() {
                    Err(PromptRefused::Busy)
                } else {
                    self.turns += 1;
                    let turn = self.turns;
                    let id = self.send(
                        "session/prompt",
                        json!({
                            "sessionId": self.session_id,
                            "prompt": [{"type": "text", "text": text}],
                        }),
                    )?;
                    self.calls.insert(id, Call::Prompt { turn });
                    self.turn = Some((turn, id));
                    self.emit(AcpEvent::TurnStarted { turn, origin, text });
                    Ok(turn)
                };
                if let Some(reply) = reply {
                    let _ = reply.send(answer);
                }
            }
            AcpCommand::Cancel => {
                if self.turn.is_some() {
                    self.out
                        .notify("session/cancel", json!({"sessionId": self.session_id}))?;
                    // The spec asks the client to answer waiting permission
                    // requests as cancelled once it cancels the turn.
                    let waiting: Vec<u64> = self.permissions.keys().copied().collect();
                    for id in waiting {
                        self.settle(id, PermissionOutcome::Cancelled, Resolver::TurnCancelled)?;
                    }
                }
            }
            AcpCommand::SetMode { mode_id } => {
                let id = self.send(
                    "session/set_mode",
                    json!({"sessionId": self.session_id, "modeId": mode_id}),
                )?;
                self.calls.insert(id, Call::SetMode { mode_id });
            }
            AcpCommand::SetConfigOption { config_id, value } => {
                let id = self.send(
                    "session/set_config_option",
                    json!({"sessionId": self.session_id, "configId": config_id, "value": value}),
                )?;
                self.calls.insert(id, Call::SetConfig);
            }
            AcpCommand::ResolvePermission {
                id,
                outcome,
                resolver,
                reply,
            } => {
                let waiting = self.permissions.contains_key(&id);
                if waiting {
                    self.settle(id, outcome, resolver)?;
                }
                if let Some(reply) = reply {
                    let _ = reply.send(waiting);
                }
            }
            AcpCommand::Shutdown => return Ok(false),
        }
        Ok(true)
    }

    fn settle(
        &mut self,
        id: u64,
        outcome: PermissionOutcome,
        resolver: Resolver,
    ) -> anyhow::Result<()> {
        let Some(waiting) = self.permissions.remove(&id) else {
            return Ok(());
        };
        self.out
            .respond(waiting.rpc_id, Ok(json!({ "outcome": outcome })))?;
        self.emit(AcpEvent::PermissionResolved {
            id,
            request: waiting.request,
            outcome,
            resolver,
        });
        Ok(())
    }

    async fn on_incoming(&mut self, message: Incoming) -> anyhow::Result<()> {
        match message {
            Incoming::Response { id, result } => match self.calls.remove(&id) {
                Some(call) => self.on_response(call, result),
                None => {
                    self.pending.insert(id, result);
                }
            },
            Incoming::Notification { method, params } => {
                if method == "session/update" {
                    if let Some(event) = parse_update(&params["update"], &mut self.tool_calls) {
                        match &event {
                            AcpEvent::ModeChanged { mode_id } => {
                                if let Some(modes) = &mut self.modes {
                                    modes.current_mode_id = mode_id.clone();
                                }
                            }
                            AcpEvent::ConfigOptions { options } => {
                                self.config_options = options.clone();
                            }
                            _ => {}
                        }
                        self.emit(event);
                    }
                } else {
                    tracing::debug!(method, "ignoring an ACP notification");
                }
            }
            Incoming::Request { id, method, params } => {
                self.on_request(id, &method, params).await?
            }
        }
        Ok(())
    }

    fn on_response(&mut self, call: Call, result: Result<Value, RpcError>) {
        match call {
            Call::Prompt { turn } => {
                if self.turn.is_some_and(|(running, _)| running == turn) {
                    self.turn = None;
                }
                // Requests of an ended turn can no longer be answered usefully.
                let stale: Vec<u64> = self.permissions.keys().copied().collect();
                for id in stale {
                    if let Some(waiting) = self.permissions.remove(&id) {
                        let _ = self.out.respond(
                            waiting.rpc_id,
                            Ok(json!({"outcome": PermissionOutcome::Cancelled})),
                        );
                        self.emit(AcpEvent::PermissionResolved {
                            id,
                            request: waiting.request,
                            outcome: PermissionOutcome::Cancelled,
                            resolver: Resolver::TurnCancelled,
                        });
                    }
                }
                let (stop_reason, error) = match result {
                    Ok(result) => (
                        result.get("stopReason").and_then(|reason| {
                            serde_json::from_value::<StopReason>(reason.clone()).ok()
                        }),
                        None,
                    ),
                    Err(error) => (None, Some(error.to_string())),
                };
                self.emit(AcpEvent::TurnEnded {
                    turn,
                    stop_reason,
                    error,
                });
            }
            Call::SetMode { mode_id } => match result {
                Ok(_) => {
                    if let Some(modes) = &mut self.modes {
                        modes.current_mode_id = mode_id.clone();
                    }
                    self.emit(AcpEvent::ModeChanged { mode_id });
                }
                Err(error) => self.notice(
                    NoticeLevel::Error,
                    format!("could not switch mode: {error}"),
                ),
            },
            Call::SetConfig => match result {
                Ok(result) => {
                    if let Some(options) = result.get("configOptions") {
                        self.config_options = parse_config_options(options);
                        self.emit(AcpEvent::ConfigOptions {
                            options: self.config_options.clone(),
                        });
                    }
                }
                Err(error) => self.notice(
                    NoticeLevel::Error,
                    format!("could not change the setting: {error}"),
                ),
            },
        }
    }

    async fn on_request(&mut self, id: Value, method: &str, params: Value) -> anyhow::Result<()> {
        let policy = self.config.policy.clone();
        let policy = &policy;
        let result = match method {
            "session/request_permission" => {
                let Some(request) = PermissionRequest::parse(&params) else {
                    return self.out.respond(
                        id,
                        Err(RpcError::invalid_params(
                            "a permission request needs a tool call and options",
                        )),
                    );
                };
                match policy.decide(&request) {
                    Verdict::Answer(outcome) => {
                        self.out.respond(id, Ok(json!({ "outcome": outcome })))?;
                        let permission = self.next_permission;
                        self.next_permission += 1;
                        self.emit(AcpEvent::PermissionResolved {
                            id: permission,
                            request,
                            outcome,
                            resolver: Resolver::Policy,
                        });
                    }
                    Verdict::Ask => {
                        let permission = self.next_permission;
                        self.next_permission += 1;
                        self.permissions.insert(
                            permission,
                            Waiting {
                                rpc_id: id,
                                request: request.clone(),
                            },
                        );
                        self.emit(AcpEvent::PermissionRequested {
                            id: permission,
                            request,
                        });
                    }
                }
                return Ok(());
            }
            "fs/read_text_file" => self.workspace.read(&params, policy).await,
            "fs/write_text_file" => self.workspace.write(&params, policy).await,
            "terminal/create" => {
                self.terminals
                    .create(&params, &self.workspace, policy)
                    .await
            }
            "terminal/output" => self.terminals.output(&params),
            "terminal/kill" => self.terminals.kill(&params),
            "terminal/release" => self.terminals.release(&params),
            "terminal/wait_for_exit" => {
                // Commands can run for minutes: answer from a task of its own.
                let terminals = self.terminals.clone();
                let out = self.out.clone();
                tokio::spawn(async move {
                    let result = terminals.wait_for_exit(&params).await;
                    let _ = out.respond(id, result);
                });
                return Ok(());
            }
            other => Err(RpcError::method_not_found(other)),
        };
        self.out.respond(id, result)
    }
}
