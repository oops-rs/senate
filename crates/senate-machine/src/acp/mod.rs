//! `senate acp`: an Agent Client Protocol agent as a Senate session.
//!
//! [`agentamer::acp`] owns the generic protocol connection, capability
//! negotiation, and per-operation host services. This harness seats the
//! session on Senate, takes deliveries and remote permission answers on a
//! private socket ([`crate::delivery::acp`]), records the transcript the
//! timeline reads ([`transcript`]), brokers both agent and host approvals
//! through the daemon and local UI ([`broker`]), and feeds a front end: the
//! inline terminal UI ([`tui`]), or plain lines without a terminal.
//!
//! Hosted (`senate spawn acp`), the daemon runs this command in a
//! Senate-owned terminal with the session key it chose; restored, it passes
//! `--resume` (`SessionStart::PreferResume`, or `--require-resume` for strict
//! `SessionStart::RequireResume`).

pub mod broker;
pub mod policy;
pub mod presets;
pub mod state;
pub mod transcript;
pub mod tui;

pub use agentamer::acp::{PermissionMode, ToolKind};

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentamer::acp::{
    AcpCommand, AcpEvent, AcpHandle, Config, PermissionOptionKind, PermissionOutcome,
    PermissionRequest, PromptOrigin, PromptRefused, Resolver, SessionStart,
};
use anyhow::Context as _;
use serde_json::{Value, json};
use tokio::io::BufReader;
use tokio::sync::mpsc;

use crate::approvals::Decision;
use crate::delivery::acp::{Receipt, RemoteAnswer, SocketRequest, write_json};
use crate::ipc::{self, AcpLaunch, AcpPermissionChange, HookEvent, HookReply, HookReport, Request};
use crate::local;
use crate::paths::{HOME_ENV, Paths};
use crate::session::{self, Runtime};

const LOCAL_TIMEOUT: Duration = Duration::from_secs(1);
const REGISTER_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(300);

const FOREIGN_HARNESS_SESSION_MARKERS: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_PID",
    "CODEX_THREAD_ID",
    "ANTIGRAVITY_CONVERSATION_ID",
];

/// How `senate acp` was asked to run.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub launch: AcpLaunch,
    /// The session key the daemon chose for a hosted session.
    pub session: Option<String>,
    /// Reopen the session recorded under `session`.
    pub resume: bool,
    /// Require exact native `session/load` restoration; never create a replacement session.
    pub require_resume: bool,
    /// Optional override for `Config::setup_timeout` (tests).
    pub setup_timeout: Option<Duration>,
    /// Optional override for `Config::authorization_timeout` (tests).
    pub authorization_timeout: Option<Duration>,
}

struct Registration<'a> {
    paths: &'a Paths,
    session_id: &'a str,
    cwd: &'a Path,
    socket: &'a Path,
    transcript: Option<PathBuf>,
}

impl Registration<'_> {
    async fn refresh(&self, event: HookEvent) -> anyhow::Result<HookReply> {
        let (facts, _) = session::gather_synced(self.paths, self.cwd, LOCAL_TIMEOUT).await;
        Ok(ipc::request(
            &self.paths.socket(),
            &Request::SessionHook(HookReport {
                event,
                session_id: self.session_id.to_owned(),
                cwd: self.cwd.to_path_buf(),
                transcript_path: self
                    .transcript
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                source: None,
                branch: facts.branch,
                git_root: facts.toplevel,
                committee_file: facts.committee_file,
                socket: Some(self.socket.to_path_buf()),
                token: None,
                // The store's owner-liveness field. MCP resolution never
                // uses this pid for ACP.
                claude_pid: Some(std::process::id()),
                ancestor_pids: vec![],
                runtime: Runtime::Acp,
                agent_env: None,
                agent_file: facts.agent_file,
                host: None,
            }),
            LOCAL_TIMEOUT,
            REGISTER_TIMEOUT,
        )
        .await?)
    }

    /// Tell the daemon a permission request now waits, or no longer does.
    fn permission(&self, permission: u64, change: AcpPermissionChange) {
        let socket = self.paths.socket();
        let request = Request::AcpPermission {
            session_id: self.session_id.to_owned(),
            permission,
            change,
        };
        tokio::spawn(async move {
            let sent: Result<Value, _> =
                ipc::request(&socket, &request, LOCAL_TIMEOUT, REGISTER_TIMEOUT).await;
            if let Err(error) = sent {
                tracing::debug!(%error, "reporting an ACP permission request to the daemon");
            }
        });
    }

    async fn end(&self) {
        let _: Result<Value, _> = ipc::request(
            &self.paths.socket(),
            &Request::SessionEnd {
                session_id: self.session_id.to_owned(),
                reason: None,
            },
            LOCAL_TIMEOUT,
            REGISTER_TIMEOUT,
        )
        .await;
    }
}

struct SocketPath(PathBuf);
impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn with_context(context: Option<&str>, text: &str) -> String {
    match context {
        Some(context) => format!("{context}\n\n{text}"),
        None => text.to_owned(),
    }
}

/// Collect configured secret environment variable names from `senate.toml`
/// (webhook `secret_env`, managed `a2a_senators` `token_env`, and
/// `a2a_secretaries` `env:VAR` header references).
pub(crate) fn configured_secret_envs(paths: &Paths) -> BTreeSet<String> {
    let mut secrets = BTreeSet::new();
    let config_path = paths.senate_toml();
    if let Ok(cfg) = crate::BridgeConfig::load_unchecked(&config_path) {
        for secret in cfg
            .triggers
            .webhooks
            .iter()
            .filter_map(|w| w.secret_env.as_ref())
        {
            secrets.insert(secret.clone());
        }
        for secret in cfg
            .managed
            .a2a_senators
            .iter()
            .filter_map(|a| a.token_env.as_ref())
        {
            secrets.insert(secret.clone());
        }
        for sec in &cfg.a2a_secretaries {
            for value in sec.headers.values() {
                if let Some(var) = value.strip_prefix("env:").filter(|v| !v.is_empty()) {
                    secrets.insert(var.to_owned());
                }
            }
        }
        return secrets;
    }
    if let Ok(raw) = std::fs::read_to_string(&config_path)
        && let Ok(doc) = raw.parse::<toml::Value>()
    {
        let webhooks = doc
            .get("webhooks")
            .or_else(|| doc.get("triggers").and_then(|t| t.get("webhooks")))
            .and_then(toml::Value::as_array);
        if let Some(webhooks) = webhooks {
            for hook in webhooks {
                if let Some(name) = hook.get("secret_env").and_then(toml::Value::as_str) {
                    secrets.insert(name.to_owned());
                }
            }
        }
        let a2a = doc
            .get("a2a_senators")
            .or_else(|| doc.get("managed").and_then(|m| m.get("a2a_senators")))
            .and_then(toml::Value::as_array);
        if let Some(senators) = a2a {
            for senator in senators {
                if let Some(name) = senator.get("token_env").and_then(toml::Value::as_str) {
                    secrets.insert(name.to_owned());
                }
            }
        }
        if let Some(secretaries) = doc.get("a2a_secretaries").and_then(toml::Value::as_array) {
            for sec in secretaries {
                if let Some(headers) = sec.get("headers").and_then(toml::Value::as_table) {
                    for val in headers.values().filter_map(toml::Value::as_str) {
                        if let Some(var) = val.strip_prefix("env:").filter(|v| !v.is_empty()) {
                            secrets.insert(var.to_owned());
                        }
                    }
                }
            }
        }
    }
    secrets
}

pub(crate) fn filter_env_pairs(
    vars: impl IntoIterator<Item = (String, String)>,
    secret_envs: &BTreeSet<String>,
) -> Vec<(OsString, OsString)> {
    vars.into_iter()
        .filter(|(key, _)| {
            let upper = key.to_ascii_uppercase();
            if upper.starts_with("SENATE_") || upper.starts_with("SENATED_") {
                return false;
            }
            if secret_envs.contains(key) {
                return false;
            }
            if FOREIGN_HARNESS_SESSION_MARKERS.contains(&key.as_str()) {
                return false;
            }
            true
        })
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect()
}

fn filtered_agent_env(paths: &Paths) -> Vec<(OsString, OsString)> {
    let secrets = configured_secret_envs(paths);
    filter_env_pairs(std::env::vars(), &secrets)
}

pub(crate) fn senate_mcp_server_entry_with_confine(
    exe: &Path,
    paths: &Paths,
    session_id: &str,
    confine_to: Option<&str>,
) -> Value {
    let mut env = vec![json!({
        "name": HOME_ENV,
        "value": crate::paths::without_verbatim(paths.home()),
    })];
    if let Some(confine) = confine_to.filter(|v| !v.is_empty()) {
        env.push(json!({
            "name": crate::testenv::CONFINE_ENV,
            "value": confine,
        }));
    }
    json!({
        "name": "senate",
        "command": crate::paths::without_verbatim(exe),
        "args": ["mcp", "--acp-session", session_id],
        "env": env,
    })
}

fn senate_mcp_server_entry(exe: &Path, paths: &Paths, session_id: &str) -> Value {
    let confine = std::env::var_os(crate::testenv::CONFINE_ENV)
        .and_then(|v| v.into_string().ok())
        .filter(|v| !v.is_empty());
    senate_mcp_server_entry_with_confine(exe, paths, session_id, confine.as_deref())
}

pub(crate) fn select_session_start(
    options_resume: bool,
    options_require_resume: bool,
    launch_require_resume: bool,
    earlier: Option<&state::Record>,
) -> anyhow::Result<(bool, SessionStart)> {
    let strict_resume = options_require_resume || (options_resume && launch_require_resume);
    let resuming = options_resume || strict_resume;
    if !resuming {
        return Ok((false, SessionStart::New));
    }
    let saved_id = earlier
        .and_then(|r| r.agent_session.clone())
        .filter(|id| !id.trim().is_empty());
    if strict_resume {
        let Some(session_id) = saved_id else {
            anyhow::bail!("strict ACP resume requires an existing recorded native session ID");
        };
        return Ok((true, SessionStart::RequireResume { session_id }));
    }
    match saved_id {
        Some(session_id) => Ok((true, SessionStart::PreferResume { session_id })),
        None => Ok((true, SessionStart::New)),
    }
}

/// What the person or Senate chose, as one of the request's options.
pub fn decision_outcome(request: &PermissionRequest, decision: Decision) -> PermissionOutcome {
    use PermissionOptionKind::*;
    let order: &[PermissionOptionKind] = match decision {
        Decision::Allow => &[AllowOnce, AllowAlways],
        Decision::AllowForSession => &[AllowAlways, AllowOnce],
        Decision::Deny => &[RejectOnce, RejectAlways],
        Decision::Cancel => &[],
    };
    order.iter().find_map(|kind| request.option(*kind)).map_or(
        PermissionOutcome::Cancelled,
        |option| PermissionOutcome::Selected {
            option_id: option.option_id.clone(),
        },
    )
}

/// For a session that could not be reloaded: what the agent should know of
/// the session it continues. Its own last words and the checkpoint notes.
fn handoff(cwd: &Path, transcript: Option<&Path>) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(path) = transcript
        && let Ok(text) = std::fs::read_to_string(path)
    {
        let recent: Vec<String> = text
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|record| {
                let role = match record["type"].as_str()? {
                    "user" => "Prompt",
                    "assistant" => "You",
                    _ => return None,
                };
                let text = record["text"].as_str()?;
                let text: String = text.chars().take(1200).collect();
                Some(format!("{role}: {text}"))
            })
            .collect();
        let start = recent.len().saturating_sub(8);
        if !recent[start..].is_empty() {
            parts.push(format!(
                "The end of the earlier conversation:\n\n{}",
                recent[start..].join("\n\n")
            ));
        }
    }
    for note in ["PROGRESS.md", "OPEN.md"] {
        if let Ok(text) = std::fs::read_to_string(cwd.join(".senate").join(note)) {
            let text: String = text.chars().take(4000).collect();
            parts.push(format!(".senate/{note}:\n\n{text}"));
        }
    }
    (!parts.is_empty()).then(|| {
        format!(
            "[senate] This Senate session was restored, but this agent cannot reload its earlier conversation, so a new one started. Continue the work from this handoff.\n\n{}",
            parts.join("\n\n")
        )
    })
}

/// Run an ACP agent as a Senate session until it ends or the person quits.
pub async fn run(paths: &Paths, cwd: &Path, options: Options) -> anyhow::Result<()> {
    paths.ensure_home()?;
    let session_id = match options.session.clone() {
        Some(key) => key,
        None => Runtime::Acp.session_key(&uuid::Uuid::new_v4().to_string()),
    };
    anyhow::ensure!(
        state::record_path(paths, &session_id).is_some(),
        "not an ACP session key: {session_id}"
    );
    let want_earlier = options.resume || options.require_resume;
    let earlier = want_earlier
        .then(|| state::load(paths, &session_id))
        .flatten();
    let mut launch = if options.launch.is_empty() {
        earlier
            .as_ref()
            .map(|record| record.launch.clone())
            .unwrap_or_default()
    } else {
        options.launch.clone()
    };
    let (resuming, session_start) = select_session_start(
        options.resume,
        options.require_resume,
        launch.require_resume,
        earlier.as_ref(),
    )?;
    // A test names its agent: finding one on PATH would start a real one.
    anyhow::ensure!(
        !(launch.command.is_empty()
            && launch.agent.is_none()
            && std::env::var_os(crate::testenv::OWNER_ENV).is_some()),
        "a test's ACP session needs its agent's command"
    );
    launch.command = presets::resolve(&launch.command, launch.agent.as_deref())
        .map_err(|error| anyhow::anyhow!(error))?;
    let mut record = state::Record {
        launch: launch.clone(),
        agent_session: earlier.as_ref().and_then(|r| r.agent_session.clone()),
        load_session: earlier.as_ref().is_some_and(|r| r.load_session),
        agent_name: earlier.as_ref().and_then(|r| r.agent_name.clone()),
    };

    let nonce = Runtime::Acp
        .native_id(&session_id)
        .unwrap_or_default()
        .to_owned();
    let path = paths
        .home()
        .join(format!("acp-{}.sock", &nonce[..nonce.len().min(36)]));
    let _ = std::fs::remove_file(&path);
    let listener = local::Listener::bind(&path).context("bind the private ACP delivery socket")?;
    let socket = SocketPath(path);
    crate::fsmode::set_mode(&socket.0, 0o600)?;

    let canonical_cwd = cwd
        .canonicalize()
        .context("ACP working directory unavailable")?;
    let mode = launch.permission_mode.unwrap_or_default();
    let (policy, mode_description) =
        policy::senate_policy(mode, launch.trust_senate_tools, true, false);
    let policy_label = format!("{mode} ({mode_description})");

    let exe = std::env::current_exe()?;
    let command: Vec<OsString> = launch.command.iter().map(OsString::from).collect();
    let (host_tx, mut host_rx) = mpsc::unbounded_channel();
    let mut config = Config::new(canonical_cwd.clone());
    config.mcp_servers = vec![senate_mcp_server_entry(&exe, paths, &session_id)];
    config.policy = policy;
    config.session = session_start;
    if let Some(setup_timeout) = options.setup_timeout {
        config.setup_timeout = setup_timeout;
    }
    config.authorization_timeout = options
        .authorization_timeout
        .unwrap_or(DEFAULT_AUTHORIZATION_TIMEOUT);
    config.clear_env = true;
    config.env = filtered_agent_env(paths);
    config.client_name = "senate".into();
    config.client_version = env!("CARGO_PKG_VERSION").into();
    broker::configure_host_capabilities(&mut config, mode);
    broker::enforce_readonly_invariants(&mut config, mode)?;
    broker::install_host_authorizer(&mut config, mode, canonical_cwd.clone(), host_tx);

    let mut spawned = agentamer::acp::spawn(&command, config)?;
    let handle = spawned.handle.clone();
    let transcript_path = state::transcript_path(paths, &session_id);
    let mut transcript: Option<transcript::Transcript> = None;
    let mut registration = Registration {
        paths,
        session_id: &session_id,
        cwd,
        socket: &socket.0,
        transcript: None,
    };

    let (ui_send, ui_inputs) = mpsc::unbounded_channel();
    let (ui_commands, mut from_ui) = mpsc::unbounded_channel();
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let mut frontend = tokio::spawn(async move {
        #[cfg(unix)]
        if interactive {
            return tui::run(ui_inputs, ui_commands, policy_label).await;
        }
        let _ = interactive;
        tui::run_plain(ui_inputs, ui_commands, policy_label).await
    });

    #[cfg(unix)]
    let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    let mut context: Option<String> = None;
    let mut registered = false;
    let mut incarnation: u64 = 0;
    let mut busy = false;
    let mut active_turn: Option<u64> = None;
    let mut saw_ready = false;
    let mut user_stopped = false;
    let mut pre_ready_error: Option<String> = None;
    let mut approvals = broker::ApprovalBroker::default();

    let result: anyhow::Result<()> = async {
        loop {
            #[cfg(unix)]
            let stop = async {
                tokio::select! {
                    _ = hangup.recv() => {}
                    _ = terminate.recv() => {}
                }
            };
            #[cfg(not(unix))]
            let stop = tokio::signal::ctrl_c();
            tokio::select! {
                biased;
                _ = stop => {
                    user_stopped = true;
                    return Ok(());
                }
                ended = &mut frontend => {
                    user_stopped = true;
                    return ended.map_err(anyhow::Error::from).and_then(|ended| ended);
                }
                event = spawned.events.recv() => {
                    let Some(event) = event else {
                        if !saw_ready {
                            pre_ready_error = Some("ACP session closed before becoming ready".into());
                        }
                        return Ok(());
                    };
                    if let Some(transcript) = &mut transcript {
                        transcript.record(&event);
                    }
                    match &event {
                        AcpEvent::Ready(info) => {
                            saw_ready = true;
                            let fallback_handoff = (resuming && !info.loaded)
                                .then(|| handoff(cwd, transcript_path.as_deref()))
                                .flatten();
                            transcript = match transcript_path
                                .as_deref()
                                .map(transcript::Transcript::open)
                                .transpose()
                            {
                                Ok(t) => t,
                                Err(error) => {
                                    tracing::warn!(%error, "the ACP transcript cannot be written");
                                    None
                                }
                            };
                            registration.transcript =
                                transcript.as_ref().map(|t| t.path().to_path_buf());
                            record.agent_session = Some(info.session_id.clone());
                            record.load_session = info.load_session;
                            record.agent_name = info.agent_name.clone();
                            // Persist state::Record ONLY after Ready succeeded.
                            state::save(paths, &session_id, &record)?;
                            let ready = registration.refresh(HookEvent::SessionStart).await?;
                            registered = true;
                            incarnation = ready.session.incarnation;
                            context = match (ready.context, fallback_handoff) {
                                (Some(a), Some(b)) => Some(format!("{b}\n\n{a}")),
                                (a, b) => b.or(a),
                            };
                            let _ = ui_send.send(tui::Input::Senator(ready.session.agent.to_string()));
                        }
                        AcpEvent::TurnStarted { turn, .. } => {
                            busy = true;
                            active_turn = Some(*turn);
                        }
                        AcpEvent::TurnEnded { turn, .. } => {
                            busy = false;
                            if active_turn == Some(*turn) {
                                active_turn = None;
                            }
                            for settled in approvals.cancel_host_for_turn(*turn) {
                                registration.permission(settled.id, AcpPermissionChange::Closed);
                                let _ = ui_send.send(tui::Input::Event(
                                    AcpEvent::PermissionResolved {
                                        id: settled.id,
                                        request: settled.ui_request,
                                        outcome: settled.outcome,
                                        resolver: settled.resolver,
                                    },
                                ));
                            }
                            if let Ok(reply) = registration.refresh(HookEvent::UserPromptSubmit).await
                                && let Some(new) = reply.context
                            {
                                context = Some(with_context(context.as_deref(), &new));
                            }
                        }
                        AcpEvent::PermissionRequested { id, request } => {
                            approvals.record_agent_requested(*id, active_turn, request.clone());
                            registration.permission(*id, AcpPermissionChange::Opened {
                                summary: crate::host_approval::tool_label(&request.summary()),
                                kind: request.tool_call.kind,
                                input: request.tool_call.raw_input.clone(),
                            });
                        }
                        AcpEvent::PermissionResolved { id, resolver, .. } => {
                            if approvals.remove_agent(*id).is_some() && *resolver != Resolver::Policy {
                                registration.permission(*id, AcpPermissionChange::Closed);
                            }
                        }
                        AcpEvent::Closed { error } => {
                            let err_copy = error.clone();
                            let _ = ui_send.send(tui::Input::Event(event));
                            if !saw_ready {
                                pre_ready_error = err_copy.or_else(|| {
                                    Some("ACP session closed before becoming ready".into())
                                });
                                return Ok(());
                            }
                            // Let the front end show why, then end.
                            let _ = tokio::time::timeout(Duration::from_secs(2), &mut frontend).await;
                            return Ok(());
                        }
                        _ => {}
                    }
                    let _ = ui_send.send(tui::Input::Event(event));
                }
                host_event = host_rx.recv() => {
                    let Some(host_event) = host_event else { continue };
                    match host_event {
                        broker::HostApprovalEvent::Requested { id, request, reply } => {
                            if let Some(opened) = approvals.record_host_requested(
                                id,
                                request,
                                reply,
                                registered,
                                &session_id,
                                incarnation,
                                record.agent_session.as_deref(),
                                active_turn,
                                &canonical_cwd,
                            ) {
                                registration.permission(
                                    opened.id,
                                    AcpPermissionChange::Opened {
                                        summary: opened.ipc_summary,
                                        kind: opened.ipc_kind,
                                        input: opened.ipc_input,
                                    },
                                );
                                let _ = ui_send.send(tui::Input::Event(
                                    AcpEvent::PermissionRequested {
                                        id: opened.id,
                                        request: opened.ui_request,
                                    },
                                ));
                            }
                        }
                        broker::HostApprovalEvent::Abandoned {
                            id,
                            connection_id,
                            operation_id,
                            turn,
                        } => {
                            if let Some(settled) =
                                approvals.abandon_host(id, connection_id, operation_id, turn)
                            {
                                registration.permission(settled.id, AcpPermissionChange::Closed);
                                let _ = ui_send.send(tui::Input::Event(
                                    AcpEvent::PermissionResolved {
                                        id: settled.id,
                                        request: settled.ui_request,
                                        outcome: settled.outcome,
                                        resolver: settled.resolver,
                                    },
                                ));
                            }
                        }
                    }
                }
                command = from_ui.recv(), if registered => {
                    match command {
                        None | Some(AcpCommand::Shutdown) => {
                            user_stopped = true;
                            return Ok(());
                        }
                        Some(AcpCommand::Prompt { text, origin, reply }) => {
                            if registered
                                && let Ok(refresh) = registration.refresh(HookEvent::UserPromptSubmit).await
                                && let Some(new) = refresh.context
                            {
                                context = Some(with_context(context.as_deref(), &new));
                            }
                            let combined = with_context(context.as_deref(), &text);
                            let outcome = handle.prompt(combined, origin).await;
                            if let Ok(turn) = outcome {
                                context = None;
                                busy = true;
                                active_turn = Some(turn);
                            }
                            if let Some(reply) = reply {
                                let _ = reply.send(outcome);
                            }
                        }
                        Some(AcpCommand::ResolvePermission {
                            id,
                            outcome,
                            resolver,
                            reply,
                        }) if broker::is_host_approval_id(id) => {
                            let accepted = match approvals.resolve_host(
                                id,
                                outcome,
                                resolver,
                                &session_id,
                                incarnation,
                                record.agent_session.as_deref(),
                                active_turn,
                                &canonical_cwd,
                            ) {
                                Some(settled) => {
                                    registration.permission(settled.id, AcpPermissionChange::Closed);
                                    let _ = ui_send.send(tui::Input::Event(
                                        AcpEvent::PermissionResolved {
                                            id: settled.id,
                                            request: settled.ui_request,
                                            outcome: settled.outcome,
                                            resolver: settled.resolver,
                                        },
                                    ));
                                    settled.accepted
                                }
                                None => false,
                            };
                            if let Some(reply) = reply {
                                let _ = reply.send(accepted);
                            }
                        }
                        Some(other) => {
                            handle.send(other);
                        }
                    }
                }
                incoming = listener.accept() => {
                    let (stream, _) = incoming?;
                    let mut stream = BufReader::new(stream);
                    let Ok(line) = tokio::time::timeout(LOCAL_TIMEOUT, ipc::read_line(&mut stream)).await else { continue };
                    let Ok(Some(line)) = line else { continue };
                    let Ok(request) = serde_json::from_str::<SocketRequest>(&line) else { continue };
                    let receipt = match request {
                        SocketRequest::Push(push) => {
                            // An expired push or a gone caller must not start
                            // a turn after the daemon scheduled a retry.
                            if push.expires_at_ms <= chrono::Utc::now().timestamp_millis()
                                || matches!(stream.get_ref().try_read(&mut [0]), Ok(0))
                            {
                                continue;
                            }
                            if push.session_id != session_id {
                                Receipt::WrongSession
                            } else if busy || !registered {
                                Receipt::Busy
                            } else {
                                // Acceptance is the handoff to the agent:
                                // ACP answers session/prompt only after the turn.
                                // Only clear one-shot handoff/context once the prompt is accepted.
                                let combined = with_context(context.as_deref(), &push.text);
                                match handle.prompt(combined, PromptOrigin::Host).await {
                                    Ok(turn) => {
                                        context = None;
                                        busy = true;
                                        active_turn = Some(turn);
                                        Receipt::Accepted
                                    }
                                    Err(PromptRefused::Busy | PromptRefused::Closed) => Receipt::Busy,
                                }
                            }
                        }
                        SocketRequest::Answer { answer } => {
                            remote_answer(
                                &handle,
                                &mut approvals,
                                &registration,
                                &ui_send,
                                &session_id,
                                incarnation,
                                record.agent_session.as_deref(),
                                active_turn,
                                &canonical_cwd,
                                answer,
                            )
                            .await
                        }
                    };
                    let _ = tokio::time::timeout(LOCAL_TIMEOUT, write_json(stream.get_mut(), &receipt)).await;
                }
            }
        }
    }
    .await;

    handle.send(AcpCommand::Shutdown);
    let task_outcome = tokio::time::timeout(Duration::from_secs(3), spawned.task).await;
    for id in approvals.open_ids() {
        registration.permission(id, AcpPermissionChange::Closed);
    }
    if registered {
        registration.end().await;
    }
    if !frontend.is_finished() {
        frontend.abort();
    }
    // The terminal must be usable again even when the front end was aborted.
    if interactive {
        let _ = std::io::Write::write_all(&mut std::io::stdout(), b"\x1b[<u\x1b[?2004l");
    }
    result?;
    if !saw_ready && !user_stopped {
        if let Ok(Ok(Err(task_error))) = task_outcome {
            return Err(task_error);
        }
        let message =
            pre_ready_error.unwrap_or_else(|| "ACP session failed before becoming ready".into());
        anyhow::bail!("{message}");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn remote_answer(
    handle: &AcpHandle,
    approvals: &mut broker::ApprovalBroker,
    registration: &Registration<'_>,
    ui_send: &mpsc::UnboundedSender<tui::Input>,
    session_id: &str,
    incarnation: u64,
    current_native_session: Option<&str>,
    active_turn: Option<u64>,
    canonical_cwd: &Path,
    answer: RemoteAnswer,
) -> Receipt {
    if answer.session_id != session_id {
        return Receipt::WrongSession;
    }
    if broker::is_host_approval_id(answer.permission) {
        let Some(ui_request) = approvals.host_ui_request(answer.permission).cloned() else {
            return Receipt::NotWaiting;
        };
        let outcome = decision_outcome(&ui_request, answer.decision);
        let resolver = Resolver::Remote {
            actor: answer.actor.clone(),
        };
        let Some(settled) = approvals.resolve_host(
            answer.permission,
            outcome,
            resolver,
            session_id,
            incarnation,
            current_native_session,
            active_turn,
            canonical_cwd,
        ) else {
            return Receipt::NotWaiting;
        };
        registration.permission(settled.id, AcpPermissionChange::Closed);
        let _ = ui_send.send(tui::Input::Event(AcpEvent::PermissionResolved {
            id: settled.id,
            request: settled.ui_request,
            outcome: settled.outcome,
            resolver: settled.resolver,
        }));
        if !settled.accepted {
            return Receipt::NotWaiting;
        }
        if answer.decision == Decision::Cancel {
            handle.send(AcpCommand::Cancel);
        }
        return Receipt::Answered;
    }

    let Some(request) = approvals
        .agent_request(answer.permission, active_turn)
        .cloned()
    else {
        return Receipt::NotWaiting;
    };
    let outcome = decision_outcome(&request, answer.decision);
    let resolver = Resolver::Remote {
        actor: answer.actor.clone(),
    };
    if !handle.resolve(answer.permission, outcome, resolver).await {
        return Receipt::NotWaiting;
    }
    if answer.decision == Decision::Cancel {
        handle.send(AcpCommand::Cancel);
    }
    Receipt::Answered
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decisions_pick_the_matching_option_or_cancel() {
        let request = PermissionRequest::parse(&json!({
            "toolCall": {"toolCallId": "c", "title": "t", "kind": "execute"},
            "options": [{"optionId":"a","name":"Allow","kind":"allow_once"},
                        {"optionId":"r","name":"Reject","kind":"reject_once"}]}))
        .unwrap();
        let selected = |id: &str| PermissionOutcome::Selected {
            option_id: id.into(),
        };
        assert_eq!(decision_outcome(&request, Decision::Allow), selected("a"));
        // No always option: once is the nearest.
        assert_eq!(
            decision_outcome(&request, Decision::AllowForSession),
            selected("a")
        );
        assert_eq!(decision_outcome(&request, Decision::Deny), selected("r"));
        assert_eq!(
            decision_outcome(&request, Decision::Cancel),
            PermissionOutcome::Cancelled
        );
    }

    #[test]
    fn a_handoff_carries_the_last_exchanges_and_checkpoint_notes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".senate")).unwrap();
        std::fs::write(dir.path().join(".senate/PROGRESS.md"), "done: parser").unwrap();
        let transcript = dir.path().join("t.jsonl");
        std::fs::write(
            &transcript,
            "{\"type\":\"user\",\"text\":\"fix it\"}\n{\"type\":\"assistant\",\"text\":\"fixed\"}\n{\"type\":\"plan\"}\n",
        )
        .unwrap();
        let note = handoff(dir.path(), Some(&transcript)).unwrap();
        assert!(note.contains("Prompt: fix it\n\nYou: fixed"), "{note}");
        assert!(
            note.contains(".senate/PROGRESS.md:\n\ndone: parser"),
            "{note}"
        );
        assert!(handoff(&dir.path().join("none"), None).is_none());
    }

    #[test]
    fn child_env_strips_senate_prefixes_secrets_and_foreign_markers_while_keeping_runtime_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        paths.ensure_home().unwrap();
        std::fs::write(
            paths.senate_toml(),
            r#"
server_url = "http://127.0.0.1:1"
token = "tok"
person = "alice"

[[webhooks]]
name = "gh"
committee = "ops"
to = "chair"
template = "push"
secret_env = "WEBHOOK_HMAC_SECRET"

[[a2a_senators]]
name = "remote-bot"
committee = "ops"
url = "http://127.0.0.1:2/"
token_env = "A2A_BEARER_SECRET"
"#,
        )
        .unwrap();
        assert!(crate::BridgeConfig::load_unchecked(&paths.senate_toml()).is_ok());

        let secrets = configured_secret_envs(&paths);
        assert!(secrets.contains("WEBHOOK_HMAC_SECRET"));
        assert!(secrets.contains("A2A_BEARER_SECRET"));

        let filtered = filter_env_pairs(
            [
                ("PATH", "/usr/bin:/bin"),
                ("HOME", "/tmp/home"),
                ("TMPDIR", "/tmp/t"),
                ("CLAUDE_CONFIG_DIR", "/tmp/claude-cfg"),
                ("CODEX_HOME", "/tmp/codex-home"),
                ("FAKE_ACP_NO_LOAD", "1"),
                ("SENATE_HOME", "/tmp/senate"),
                ("senate_agent", "chair"),
                ("SENATED_CONFIG", "/etc/senated.toml"),
                ("WEBHOOK_HMAC_SECRET", "top-secret-1"),
                ("A2A_BEARER_SECRET", "top-secret-2"),
                ("CLAUDECODE", "1"),
                ("CLAUDE_CODE_ENTRYPOINT", "cli"),
                ("CLAUDE_CODE_SESSION_ID", "abc"),
                ("CLAUDE_CODE_MESSAGING_SOCKET", "/tmp/s.sock"),
                ("CLAUDE_CODE_MESSAGING_TOKEN", "tok"),
                ("CLAUDE_PID", "99"),
                ("CODEX_THREAD_ID", "th-1"),
                ("ANTIGRAVITY_CONVERSATION_ID", "conv-1"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned())),
            &secrets,
        );
        let keys: BTreeSet<String> = filtered
            .into_iter()
            .map(|(k, _)| k.into_string().unwrap())
            .collect();
        for expected in [
            "PATH",
            "HOME",
            "TMPDIR",
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "FAKE_ACP_NO_LOAD",
        ] {
            assert!(keys.contains(expected), "missing {expected} in {keys:?}");
        }
        assert_eq!(keys.len(), 6, "unexpected keys survived: {keys:?}");
    }

    #[test]
    fn explicit_session_start_selection_enforces_strict_vs_preferred_resume() {
        let record = state::Record {
            launch: AcpLaunch::default(),
            agent_session: Some("native-123".into()),
            load_session: true,
            agent_name: None,
        };
        let empty_record = state::Record::default();

        // Fresh launch (even if profile carries launch.require_resume = true).
        let (resuming, start) = select_session_start(false, false, true, None).unwrap();
        assert!(!resuming);
        assert!(matches!(start, SessionStart::New));

        // Standard resume with recorded native ID -> PreferResume.
        let (resuming, start) = select_session_start(true, false, false, Some(&record)).unwrap();
        assert!(resuming);
        assert!(
            matches!(start, SessionStart::PreferResume { session_id } if session_id == "native-123")
        );

        // Standard resume without recorded native ID -> New.
        let (resuming, start) =
            select_session_start(true, false, false, Some(&empty_record)).unwrap();
        assert!(resuming);
        assert!(matches!(start, SessionStart::New));

        // Strict resume (--require-resume or launch.require_resume on resume) -> RequireResume.
        let (resuming, start) = select_session_start(false, true, false, Some(&record)).unwrap();
        assert!(resuming);
        assert!(
            matches!(start, SessionStart::RequireResume { session_id } if session_id == "native-123")
        );
        let (resuming, start) = select_session_start(true, false, true, Some(&record)).unwrap();
        assert!(resuming);
        assert!(
            matches!(start, SessionStart::RequireResume { session_id } if session_id == "native-123")
        );

        // Strict resume without recorded native ID -> fails closed!
        assert!(select_session_start(true, true, false, None).is_err());
        assert!(select_session_start(true, true, false, Some(&empty_record)).is_err());
    }
}
