//! `senate acp`: an Agent Client Protocol agent as a Senate session.
//!
//! [`agentamer::acp`] owns the generic protocol connection, capability
//! negotiation, and per-operation host services. This harness seats the
//! session on Senate, takes deliveries and remote permission answers on a
//! private socket ([`crate::delivery::acp`]), records the transcript the
//! timeline reads ([`transcript`]), brokers both agent and host approvals
//! through the daemon and local UI, and feeds a front end: the
//! inline terminal UI ([`tui`]), or plain lines without a terminal.
//!
//! Hosted (`senate spawn acp`), the daemon runs this command in a
//! Senate-owned terminal with the session key it chose; restored, it passes
//! `--resume` (`SessionStart::PreferResume`, or `--require-resume` for strict
//! `SessionStart::RequireResume`).

mod broker;
pub(crate) mod policy;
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
pub(crate) const START_REGISTRATION_TIMEOUT: Duration = Duration::from_secs(15);
const REGISTER_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(300);

const FOREIGN_HARNESS_SESSION_MARKERS: &[&str] = &[
    "CLAUDECODE",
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

/// One in-flight IPC call and one replaceable snapshot. A busy history
/// index must not stall approval, delivery or cancellation on the event loop.
struct UsageReporter {
    latest: tokio::sync::watch::Sender<(u64, u64)>,
    task: tokio::task::JoinHandle<()>,
}

impl UsageReporter {
    fn start(socket: PathBuf, session_id: String, native_id: String, incarnation: u64) -> Self {
        let native_id = crate::context::source::acp_reference(&session_id, &native_id);
        let (latest, mut updates) = tokio::sync::watch::channel((0, 0));
        let task = tokio::spawn(async move {
            while updates.changed().await.is_ok() {
                let (size, used) = *updates.borrow_and_update();
                let request = Request::AcpUsage {
                    session_id: session_id.clone(),
                    native_id: native_id.clone(),
                    incarnation,
                    size,
                    used,
                };
                let _: Result<bool, _> =
                    ipc::request(&socket, &request, LOCAL_TIMEOUT, LOCAL_TIMEOUT).await;
            }
        });
        Self { latest, task }
    }

    async fn finish(mut self) {
        drop(self.latest);
        if tokio::time::timeout(LOCAL_TIMEOUT, &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
            let _ = self.task.await;
        }
    }
}

struct Registration<'a> {
    paths: &'a Paths,
    session_id: &'a str,
    cwd: &'a Path,
    socket: &'a Path,
    transcript: Option<PathBuf>,
    incarnation: u64,
}

impl Registration<'_> {
    async fn refresh(&self, event: HookEvent) -> anyhow::Result<HookReply> {
        let (facts, _) = session::gather_synced(self.paths, self.cwd, LOCAL_TIMEOUT).await;
        let reply: HookReply = ipc::request(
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
            if event == HookEvent::SessionStart {
                START_REGISTRATION_TIMEOUT
            } else {
                REGISTER_TIMEOUT
            },
        )
        .await?;
        Ok(reply)
    }

    // A hook can predate a daemon restart. Authenticate each connection
    // through the configured bridge without draining pending hook context.
    async fn authenticates(&self, incoming: &local::Stream) -> bool {
        use crate::delivery::acp::{from_daemon, peer_pid};
        let Some(pid) = peer_pid(incoming) else {
            return false;
        };
        let path = self.paths.socket();
        let Ok(Ok(bridge)) =
            tokio::time::timeout(LOCAL_TIMEOUT, local::Stream::connect(&path)).await
        else {
            return false;
        };
        if !from_daemon(&bridge, Some(pid)) {
            return false;
        }
        let request = Request::AcpVerify {
            session_id: self.session_id.to_owned(),
            socket: self.socket.to_owned(),
            incarnation: self.incarnation,
        };
        matches!(ipc::IpcClient::from_stream(&path, bridge).call::<u32>(&request, LOCAL_TIMEOUT).await,
            Ok(verified) if verified == pid)
    }

    /// Tell the daemon a permission request now waits, or no longer does.
    async fn permission(&self, permission: u64, change: AcpPermissionChange) {
        let socket = self.paths.socket();
        let request = Request::AcpPermission {
            session_id: self.session_id.to_owned(),
            permission,
            socket: self.socket.to_owned(),
            incarnation: self.incarnation,
            change,
        };
        // Serialize Opened and Closed. A detached Opened arriving after
        // Closed would resurrect a prompt that can never be answered.
        let sent: Result<Value, _> =
            ipc::request(&socket, &request, LOCAL_TIMEOUT, REGISTER_TIMEOUT).await;
        if let Err(error) = sent {
            tracing::debug!(%error, "reporting an ACP permission request to the daemon");
        }
    }

    async fn settled(&self, settled: broker::SettledHostApproval) -> tui::Input {
        self.permission(settled.id, AcpPermissionChange::Closed)
            .await;
        tui::Input::Event(AcpEvent::PermissionResolved {
            id: settled.id,
            request: settled.ui_request,
            outcome: settled.outcome,
            resolver: settled.resolver,
        })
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

fn pending_context(restored: Option<&str>, context: Option<&str>) -> Option<String> {
    match (restored, context) {
        (Some(restored), Some(context)) => Some(format!("{restored}\n\n{context}")),
        (restored, context) => restored.or(context).map(str::to_owned),
    }
}

/// Queue hook context for the next host delivery, once: personal turns
/// leave it pending and each one refreshes it.
fn add_context(context: &mut Option<String>, new: &str) {
    if !context
        .as_deref()
        .is_some_and(|pending| pending.contains(new))
    {
        *context = Some(with_context(context.as_deref(), new));
    }
}

fn with_context(context: Option<&str>, text: &str) -> String {
    match context {
        Some(context) => format!("{context}\n\n{text}"),
        None => text.to_owned(),
    }
}

/// Collect secret variable names from the active machine configuration
/// (webhook `secret_env`, managed `a2a_senators` `token_env`, and
/// `a2a_secretaries` `env:VAR` header references).
pub(crate) fn configured_secret_envs(paths: &Paths) -> anyhow::Result<BTreeSet<String>> {
    let mut secrets = BTreeSet::new();
    let config_path = paths.config();
    for path in [paths.senate_toml(), paths.home().join("bridge.toml")] {
        if path.try_exists()? {
            anyhow::ensure!(path == config_path, "machine configuration changed");
            break;
        }
        if std::fs::symlink_metadata(&path).is_ok() {
            anyhow::bail!("broken machine configuration link");
        }
    }
    let cfg = match crate::BridgeConfig::load_unchecked(&config_path) {
        Ok(cfg) => cfg,
        Err(crate::config::ConfigError::Missing(_)) if !config_path.try_exists()? => {
            return Ok(secrets);
        }
        Err(_) => anyhow::bail!(
            "cannot determine private environment variables from the machine configuration"
        ),
    };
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
    Ok(secrets)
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
            if secret_envs
                .iter()
                .any(|name| name.eq_ignore_ascii_case(key))
            {
                return false;
            }
            if FOREIGN_HARNESS_SESSION_MARKERS.contains(&upper.as_str())
                || upper.starts_with("CLAUDE_CODE_")
            {
                return false;
            }
            true
        })
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect()
}

fn filtered_agent_env(paths: &Paths) -> anyhow::Result<Vec<(OsString, OsString)>> {
    let secrets = configured_secret_envs(paths)?;
    let vars = std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)));
    Ok(filter_env_pairs(vars, &secrets))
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

fn select_session_start(
    earlier: Option<&state::Record>,
    strict: bool,
) -> anyhow::Result<SessionStart> {
    let Some(record) = earlier else {
        return Ok(SessionStart::New);
    };
    // An incomplete local record says nothing about whether the agent
    // still has this conversation. Only an explicit load can establish that.
    let session_id = record
        .agent_session
        .clone()
        .filter(|id| !id.trim().is_empty())
        .context("ACP resume requires a recorded native session ID")?;
    Ok(if strict {
        SessionStart::RequireResume { session_id }
    } else {
        SessionStart::PreferResume { session_id }
    })
}

/// What the person or Senate chose, as one of the request's options.
pub fn decision_outcome(request: &PermissionRequest, decision: Decision) -> PermissionOutcome {
    use PermissionOptionKind::*;
    let order: &[PermissionOptionKind] = match decision {
        Decision::Allow => &[AllowOnce],
        Decision::AllowForSession => &[AllowAlways],
        Decision::Deny => &[RejectOnce],
        Decision::Cancel => &[],
    };
    order.iter().find_map(|kind| request.option(*kind)).map_or(
        PermissionOutcome::Cancelled,
        |option| PermissionOutcome::Selected {
            option_id: option.option_id.clone(),
        },
    )
}

fn permission_notice(request: &PermissionRequest) -> AcpPermissionChange {
    let decisions = [
        Decision::Allow,
        Decision::AllowForSession,
        Decision::Deny,
        Decision::Cancel,
    ]
    .into_iter()
    .filter(|d| {
        *d == Decision::Cancel || decision_outcome(request, *d) != PermissionOutcome::Cancelled
    })
    .collect();
    AcpPermissionChange::Opened {
        kind: request.tool_call.kind,
        decisions,
    }
}

/// For a session that could not be reloaded: what the agent should know of
/// the session it continues. Its own last words and the checkpoint notes.
fn handoff(cwd: &Path, transcript: Option<&Path>) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(path) = transcript
        && let (Some(root), Some(name)) = (path.parent(), path.file_name())
        && let Ok(text) = transcript::excerpt(root, None, Path::new(name), true)
    {
        let recent: Vec<String> = text
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .flat_map(crate::timeline::handoff_items)
            .filter_map(|item| {
                use crate::ipc::TimelineKind;
                let (role, text) = match item {
                    TimelineKind::UserMessage { text } => ("Prompt".to_owned(), text),
                    TimelineKind::AssistantMessage { text } => ("You".to_owned(), text),
                    TimelineKind::SenateMessage {
                        committee: Some(c),
                        seq: Some(seq),
                        from: Some(sender),
                        text,
                        ..
                    } => (format!("Senate {c} #{seq} from {sender}"), text),
                    TimelineKind::SenateMessage { text, .. } => ("Senate".to_owned(), text),
                    _ => return None,
                };
                let text: String = text.chars().take(1200).collect();
                Some(format!("{role}: {}", text.replace('\n', "\n  ")))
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
        if let Ok(text) = transcript::excerpt(cwd, Some(".senate"), Path::new(note), false) {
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

// Keep hosted agents in their terminal's process group. For standalone sessions
// Agentamer owns the child and we own only cleanup of its process group.
#[cfg(unix)]
struct AgentGroup(rustix::process::Pid);
#[cfg(unix)]
impl Drop for AgentGroup {
    fn drop(&mut self) {
        let _ = rustix::process::kill_process_group(self.0, rustix::process::Signal::KILL);
    }
}
#[cfg(unix)]
fn standalone_child(
    command: &[OsString],
    config: &Config,
) -> anyhow::Result<(tokio::process::Child, AgentGroup)> {
    use std::process::Stdio;
    let (program, args) = command.split_first().context("missing ACP agent")?;
    let child = tokio::process::Command::new(program)
        .args(args)
        .env_clear()
        .envs(config.env.iter().cloned())
        .current_dir(&config.cwd)
        .process_group(0)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let group = AgentGroup(
        child
            .id()
            .and_then(|pid| rustix::process::Pid::from_raw(pid as i32))
            .context("missing ACP group")?,
    );
    Ok((child, group))
}

#[cfg(unix)]
fn standalone_agent(
    command: &[OsString],
    config: Config,
) -> anyhow::Result<(agentamer::acp::Spawned, AgentGroup)> {
    let (mut child, group) = standalone_child(command, &config)?;
    let input = child.stdin.take().context("missing ACP stdin")?;
    let output = child.stdout.take().context("missing ACP stdout")?;
    Ok((
        agentamer::acp::start(output, input, config, Some(child)),
        group,
    ))
}

/// Run an ACP agent as a Senate session until it ends or the person quits.
pub async fn run(paths: &Paths, cwd: &Path, options: Options) -> anyhow::Result<()> {
    paths.ensure_home()?;
    anyhow::ensure!(
        !(options.resume || options.require_resume) || options.session.is_some(),
        "ACP resume requires --session"
    );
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
    anyhow::ensure!(
        !want_earlier || earlier.is_some(),
        "missing or invalid ACP session record"
    );
    let mut launch = earlier.as_ref().map_or_else(
        || options.launch.clone(),
        |r| r.launch.overridden_by(&options.launch),
    );
    launch.require_resume |= options.require_resume;
    let session_start = select_session_start(earlier.as_ref(), launch.require_resume)?;
    // A test names its agent: finding one on PATH would start a real one.
    anyhow::ensure!(
        !(launch.command.is_empty()
            && launch.agent.is_none()
            && std::env::var_os(crate::testenv::OWNER_ENV).is_some()),
        "a test's ACP session needs its agent's command"
    );
    launch.command = presets::resolve(&launch.command, launch.agent.as_deref())
        .map_err(|error| anyhow::anyhow!(error))?;
    launch.agent = None;
    let mut record = state::Record {
        launch: launch.clone(),
        agent_session: earlier.as_ref().and_then(|r| r.agent_session.clone()),
        load_session: earlier.as_ref().is_some_and(|r| r.load_session),
        agent_name: earlier.as_ref().and_then(|r| r.agent_name.clone()),
    };

    // Never unlink another incarnation's socket or let a stale answer
    // reconnect to a new process with the same logical session key.
    let path = paths
        .home()
        .join(format!("acp-{}.sock", uuid::Uuid::new_v4()));
    let listener = local::Listener::bind(&path).context("bind the private ACP delivery socket")?;
    let socket = SocketPath(path);
    crate::fsmode::set_mode(&socket.0, 0o600)?;

    let canonical_cwd = cwd
        .canonicalize()
        .context("ACP working directory unavailable")?;
    let mode = launch.permission_mode.unwrap_or_default();

    let exe = std::env::current_exe()?;
    let command: Vec<OsString> = launch.command.iter().map(OsString::from).collect();
    let (host_tx, mut host_rx) = mpsc::unbounded_channel();
    let mut config = Config::new(canonical_cwd.clone());
    config.mcp_servers = vec![senate_mcp_server_entry(&exe, paths, &session_id)];
    let (policy, description) =
        policy::senate_policy(mode, launch.trust_senate_tools, &config.mcp_servers, false);
    let policy_label = format!("{mode} ({description})");
    config.policy = policy;
    config.session = session_start;
    if let Some(setup_timeout) = options.setup_timeout {
        config.setup_timeout = setup_timeout;
    }
    config.authorization_timeout = options
        .authorization_timeout
        .unwrap_or(DEFAULT_AUTHORIZATION_TIMEOUT);
    config.clear_env = true;
    config.env = filtered_agent_env(paths)?;
    config.client_name = "senate".into();
    config.client_version = env!("CARGO_PKG_VERSION").into();
    broker::configure_host_capabilities(&mut config, mode);
    broker::enforce_readonly_invariants(&mut config, mode)?;
    broker::install_host_authorizer(&mut config, mode, canonical_cwd.clone(), host_tx);

    #[cfg(unix)]
    let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    #[cfg(unix)]
    let (mut spawned, _group) = if std::env::var_os(crate::paths::HOSTED_HOME_ENV).is_some() {
        (agentamer::acp::spawn(&command, config)?, None)
    } else {
        let (spawned, group) = standalone_agent(&command, config)?;
        (spawned, Some(group))
    };
    #[cfg(not(unix))]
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
        incarnation: 0,
    };

    // Keep the projection bounded even when the terminal stops draining.
    let (ui_send, ui_inputs) = mpsc::channel(128);
    let show = |input| display(&ui_send, input);
    let (ui_commands, mut from_ui) = mpsc::channel(32);

    // Leave redirected streams and consoles without VT support in line mode.
    #[cfg(windows)]
    let console = interactive.then(tui::Console::open).and_then(Result::ok);
    // Restore the console modes only after the final terminal reset on abort.
    #[cfg(windows)]
    let _console_guard = console.as_ref().map(|c| c.events.clone());
    let modes = tui::TerminalModes::default();
    let frontend_modes = modes.clone();
    let mut frontend = tokio::spawn(async move {
        #[cfg(windows)]
        if let Some(console) = console {
            return tui::run_interactive(
                console,
                frontend_modes,
                ui_inputs,
                ui_commands,
                policy_label,
            )
            .await;
        }
        #[cfg(unix)]
        if interactive {
            return tui::run_interactive(frontend_modes, ui_inputs, ui_commands, policy_label)
                .await;
        }
        let _ = interactive;
        tui::run_plain(ui_inputs, ui_commands, policy_label).await
    });

    // Senate hook context goes only with host deliveries; a restore
    // handoff goes once with the next prompt of either origin.
    let mut context: Option<String> = None;
    let mut restored: Option<String> = None;
    let mut submitted = None;
    let mut waiting_shown = false;
    let mut registered = false;
    let mut incarnation: u64 = 0;
    let mut active_turn: Option<u64> = None;
    let mut reporter = None;
    let mut replaying = true;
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
            let scope = broker::Scope {
                session_id: &session_id,
                incarnation,
                native: record.agent_session.as_deref(),
                turn: active_turn,
                workspace: &canonical_cwd,
            };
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
                    // Only TurnStarted establishes a submission. Keep the raw prompt
                    // intact for older readers and project the same boundaries live.
                    if let AcpEvent::TurnStarted { turn, origin, text } = &event
                        && let Some((number, start)) = submitted.take()
                    {
                        anyhow::ensure!(*turn == number, "unexpected ACP turn");
                        active_turn = Some(*turn);
                        waiting_shown = false;
                        let parts = transcript::Parts { start, origin: origin.clone() };
                        if let Some(transcript) = &mut transcript {
                            transcript.prompt(text, &parts);
                        }
                        show(tui::Input::Prompt {
                            origin: origin.clone(),
                            items: crate::timeline::prompt_items(text, parts),
                        })?;
                        continue;
                    }
                    if let Some(transcript) = &mut transcript {
                        transcript.record(&event);
                    }
                    match &event {
                        AcpEvent::Ready(info) => {
                            saw_ready = true;
                            let fallback_handoff = info.fallback.is_some()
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
                            let ready = registration.refresh(HookEvent::SessionStart).await?;
                            registration.incarnation=ready.session.incarnation;
                            registered = true;
                            state::save(paths, &session_id, &record)?;
                            incarnation = ready.session.incarnation;
                            replaying = false;
                            if ready.observe_acp {
                                reporter = Some(UsageReporter::start(
                                    paths.socket(), session_id.clone(), info.session_id.clone(), incarnation,
                                ));
                            }
                            context = ready.context;
                            restored = fallback_handoff;
                            show(tui::Input::Senator(ready.session.agent.to_string()))?;
                        }
                        AcpEvent::Replaying => replaying = true,
                        AcpEvent::Usage { .. } if replaying => continue,
                        AcpEvent::Usage { size, used } if *size > 0 => {
                            if let Some(reporter) = &reporter {
                                reporter.latest.send_replace((*size, *used));
                            }
                        }
                        AcpEvent::TurnStarted { turn, .. } => {
                            active_turn = Some(*turn);
                        }
                        AcpEvent::TurnEnded { turn, .. } => {
                            if active_turn == Some(*turn) {
                                active_turn = None;
                            }
                            for settled in approvals.cancel_host_for_turn(*turn) {
                                show(registration.settled(settled).await)?;
                            }
                            if let Ok(reply) = registration.refresh(HookEvent::UserPromptSubmit).await
                                && let Some(new) = reply.context
                            {
                                add_context(&mut context, &new);
                            }
                        }
                        AcpEvent::PermissionRequested { id, request } => {
                            approvals.record_agent_requested(*id, active_turn, request.clone());
                            registration.permission(*id,permission_notice(request)).await;
                        }
                        AcpEvent::PermissionResolved { id, resolver, .. } => {
                            if approvals.remove_agent(*id).is_some() && *resolver != Resolver::Policy {
                                registration.permission(*id, AcpPermissionChange::Closed).await;
                            }
                        }
                        AcpEvent::Closed { error } => {
                            let err_copy = error.clone();
                            show(tui::Input::Event(event))?;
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
                    show(tui::Input::Event(event))?;
                }
                Some(host_event) = host_rx.recv() => {
                    match host_event {
                        broker::HostApprovalEvent::Requested { id, request, reply } => {
                            if let Some(opened) = approvals.record_host_requested(
                                id,
                                request,
                                reply,
                                registered,
                                scope,
                            ) {
                                registration.permission(
                                    opened.id,
                                    permission_notice(&opened.ui_request),
                                ).await;
                                show(tui::Input::Event(
                                    AcpEvent::PermissionRequested {
                                        id: opened.id,
                                        request: opened.ui_request,
                                    },
                                ))?;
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
                                show(registration.settled(settled).await)?;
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
                            if active_turn.is_some() {
                                show(tui::Input::Deferred(text))?;
                                if let Some(reply) = reply {
                                    let _ = reply.send(Err(PromptRefused::Busy));
                                }
                                continue;
                            }
                            if let Ok(refresh) = registration.refresh(HookEvent::UserPromptSubmit).await
                                && let Some(new) = refresh.context
                            {
                                add_context(&mut context, &new);
                            }
                            // A personal prompt is sent as typed: pending Senate
                            // context waits for the next host delivery.
                            let host = origin == PromptOrigin::Host;
                            let pending = if host {
                                pending_context(restored.as_deref(), context.as_deref())
                            } else {
                                restored.clone()
                            };
                            let combined = with_context(pending.as_deref(), &text);
                            let start = combined.len() - text.len();
                            let outcome = handle.prompt(combined, origin).await;
                            if let Ok(turn) = outcome {
                                submitted = Some((turn, start));
                                restored = None;
                                if host {
                                    context = None;
                                }
                                active_turn = Some(turn);
                            } else if matches!(outcome, Err(PromptRefused::Busy)) {
                                show(tui::Input::Deferred(text))?;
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
                                scope,
                            ) {
                                Some(settled) => {
                                    let accepted = settled.accepted;
                                    show(registration.settled(settled).await)?;
                                    accepted
                                }
                                None => false,
                            };
                            if let Some(reply) = reply {
                                let _ = reply.send(accepted);
                            }
                        }
                        Some(other) => {
                            anyhow::ensure!(handle.send(other), "ACP command queue unavailable");
                        }
                    }
                }
                incoming = listener.accept() => {
                    let (stream, _) = incoming?;
                    if !registered || !registration.authenticates(&stream).await { continue; }
                    let mut stream = BufReader::new(stream);
                    let Ok(line) = tokio::time::timeout(LOCAL_TIMEOUT, ipc::read_line(&mut stream)).await else { continue };
                    let Ok(Some(line)) = line else { continue };
                    let Ok(request) = serde_json::from_str::<SocketRequest>(&line) else { continue };
                    let mut settlement=None;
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
                            } else if active_turn.is_some() {
                                if !waiting_shown {
                                    show(tui::Input::Waiting)?;
                                    waiting_shown = true;
                                }
                                Receipt::Busy
                            } else {
                                // Acceptance is the handoff to the agent:
                                // ACP answers session/prompt only after the turn.
                                // Only clear one-shot handoff/context once the prompt is accepted.
                                let pending = pending_context(restored.as_deref(), context.as_deref());
                                let combined = with_context(pending.as_deref(), &push.text);
                                let start = combined.len() - push.text.len();
                                match handle.prompt(combined, PromptOrigin::Host).await {
                                    Ok(turn) => {
                                        submitted = Some((turn, start));
                                        restored = None;
                                        context = None;
                                        active_turn = Some(turn);
                                        Receipt::Accepted
                                    }
                                    Err(PromptRefused::Busy | PromptRefused::Closed) => Receipt::Busy,
                                }
                            }
                        }
                        SocketRequest::Answer { answer } => {
                            if matches!(stream.get_ref().try_read(&mut [0]), Ok(0)) {
                                continue;
                            }
                            remote_answer(
                                &handle,
                                &mut approvals,
                                &mut settlement,
                                scope,
                                answer,
                            )
                            .await
                        }
                    };
                    acknowledge(stream.get_mut(),receipt,async {
                        if let Some(settled)=settlement {show(registration.settled(settled).await)?;}
                        Ok(())
                    }).await?;
                }
            }
        }
    }
    .await;

    handle.send(AcpCommand::Shutdown);
    let task_outcome = tokio::time::timeout(Duration::from_secs(4), &mut spawned.task).await;
    if task_outcome.is_err() {
        spawned.task.abort();
        let _ = spawned.task.await;
    }
    let _ = tokio::time::timeout(REGISTER_TIMEOUT, async {
        for id in approvals.open_ids() {
            registration
                .permission(id, AcpPermissionChange::Closed)
                .await;
        }
    })
    .await;
    if let Some(reporter) = reporter {
        reporter.finish().await;
    }
    if registered {
        registration.end().await;
    }
    if !frontend.is_finished() {
        frontend.abort();
        let _ = frontend.await;
    }
    // The terminal must be usable again even when the front end was aborted.
    if let Some(reset) = modes.take_reset() {
        let _ =
            tokio::time::timeout(LOCAL_TIMEOUT, tui::Output::stdout().write(reset.into())).await;
    }
    result?;
    let task_result = task_outcome.context("ACP shutdown timed out")??;
    if !user_stopped {
        task_result?;
    }
    if !saw_ready && !user_stopped {
        let message =
            pre_ready_error.unwrap_or_else(|| "ACP session failed before becoming ready".into());
        anyhow::bail!("{message}");
    }
    Ok(())
}

fn display(ui: &mpsc::Sender<tui::Input>, input: tui::Input) -> anyhow::Result<()> {
    ui.try_send(input)
        .map_err(|_| anyhow::anyhow!("ACP display unavailable"))
}

async fn acknowledge(
    out: &mut (impl tokio::io::AsyncWrite + Unpin),
    receipt: Receipt,
    cleanup: impl std::future::Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    let _ = tokio::time::timeout(LOCAL_TIMEOUT, write_json(out, &receipt)).await;
    cleanup.await
}

async fn remote_answer(
    handle: &AcpHandle,
    approvals: &mut broker::ApprovalBroker,
    settlement: &mut Option<broker::SettledHostApproval>,
    scope: broker::Scope<'_>,
    answer: RemoteAnswer,
) -> Receipt {
    if answer.session_id != scope.session_id {
        return Receipt::WrongSession;
    }
    if broker::is_host_approval_id(answer.permission) {
        let Some(ui_request) = approvals.host_ui_request(answer.permission).cloned() else {
            return Receipt::NotWaiting;
        };
        let outcome = decision_outcome(&ui_request, answer.decision);
        if answer.decision != Decision::Cancel && outcome == PermissionOutcome::Cancelled {
            return Receipt::NotWaiting;
        }
        let resolver = Resolver::Remote {
            actor: answer.actor.clone(),
        };
        let Some(settled) = approvals.resolve_host(answer.permission, outcome, resolver, scope)
        else {
            return Receipt::NotWaiting;
        };
        let accepted = settled.accepted;
        *settlement = Some(settled);
        if !accepted {
            return Receipt::NotWaiting;
        }
        if answer.decision == Decision::Cancel {
            handle.send(AcpCommand::Cancel);
        }
        return Receipt::Answered(answer.decision);
    }

    let Some(request) = approvals
        .agent_request(answer.permission, scope.turn)
        .cloned()
    else {
        return Receipt::NotWaiting;
    };
    let outcome = decision_outcome(&request, answer.decision);
    if answer.decision != Decision::Cancel && outcome == PermissionOutcome::Cancelled {
        return Receipt::NotWaiting;
    }
    let resolver = Resolver::Remote {
        actor: answer.actor.clone(),
    };
    if !handle.resolve(answer.permission, outcome, resolver).await {
        return Receipt::NotWaiting;
    }
    if answer.decision == Decision::Cancel {
        handle.send(AcpCommand::Cancel);
    }
    Receipt::Answered(answer.decision)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_authorizes_replacement_daemon_without_context() -> anyhow::Result<()> {
        let home = crate::testenv::short_tempdir()?;
        let paths = Paths::new(home.path());
        let listener = local::Listener::bind(paths.socket())?;
        let registration = Registration {
            paths: &paths,
            cwd: home.path(),
            socket: &home.path().join("adapter"),
            session_id: "acp:test",
            transcript: None,
            incarnation: 1,
        };
        let server = async {
            let (stream, _) = listener.accept().await?;
            let mut reader = BufReader::new(stream);
            assert!(ipc::read_line(&mut reader).await?.is_some());
            let now = chrono::Utc::now();
            let reply = ipc::Reply::ok(&json!({
                "acp_daemon_pid": std::process::id(), "delivered": 0,
                "session": {"session_id":"acp:test", "agent":"test", "agent_source":"session",
                    "runtime":"acp", "incarnation":1, "cwd":home.path(), "state":"live",
                    "started_at":now, "last_seen":now}
            }));
            write_json(reader.get_mut(), &reply).await
        };
        let (reply, ()) =
            tokio::try_join!(registration.refresh(HookEvent::UserPromptSubmit), server)?;
        assert!(reply.context.is_none());
        let _client = local::Stream::connect(&paths.socket()).await?;
        let (peer, _) = listener.accept().await?;
        assert!(crate::delivery::acp::from_daemon(
            &peer,
            reply.acp_daemon_pid
        ));
        Ok(())
    }

    #[tokio::test]
    async fn full_display_fails_after_accepted_receipt() {
        let (ui, _rx) = mpsc::channel(1);
        display(&ui, tui::Input::Senator("full".into())).unwrap();
        let mut out = Vec::new();
        let result=acknowledge(&mut out,Receipt::Answered(Decision::Deny),async{
            display(&ui,tui::Input::Event(AcpEvent::PermissionResolved{
                id:1,request:PermissionRequest::parse(&json!({"toolCall":{"toolCallId":"a"},"options":[{"optionId":"x","name":"Deny","kind":"reject_once"}]})).unwrap(),resolver:Resolver::Remote{actor:None},outcome:PermissionOutcome::Cancelled
            }))
        }).await;
        assert!(result.is_err());
        assert_eq!(
            serde_json::from_slice::<Receipt>(&out).unwrap(),
            Receipt::Answered(Decision::Deny)
        );
    }

    #[tokio::test]
    async fn receipt_precedes_blocked_close() {
        let (mut out, input) = tokio::io::duplex(256);
        let mut input = BufReader::new(input);
        let (release, closed) = tokio::sync::oneshot::channel();
        let writer = acknowledge(&mut out, Receipt::Answered(Decision::Allow), async {
            closed.await?;
            Ok(())
        });
        tokio::pin!(writer);
        assert!(futures::poll!(&mut writer).is_pending());
        let mut read = std::pin::pin!(ipc::read_line(&mut input));
        let std::task::Poll::Ready(Ok(Some(line))) = futures::poll!(&mut read) else {
            panic!("receipt was delayed")
        };
        assert_eq!(
            serde_json::from_str::<Receipt>(&line).unwrap(),
            Receipt::Answered(Decision::Allow)
        );
        release.send(()).unwrap();
        writer.await.unwrap();
    }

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
        // A missing persistent grant must not silently execute a one-shot grant.
        assert_eq!(
            decision_outcome(&request, Decision::AllowForSession),
            PermissionOutcome::Cancelled
        );
        assert_eq!(decision_outcome(&request, Decision::Deny), selected("r"));
        let persistent = PermissionRequest::parse(&json!({
            "toolCall": {"toolCallId": "c", "kind": "edit"},
            "options": [{"optionId":"always","name":"Always","kind":"allow_always"}]}))
        .unwrap();
        assert_eq!(
            decision_outcome(&persistent, Decision::Allow),
            PermissionOutcome::Cancelled
        );
        assert_eq!(
            decision_outcome(&persistent, Decision::AllowForSession),
            selected("always")
        );
        assert_eq!(
            decision_outcome(&request, Decision::Cancel),
            PermissionOutcome::Cancelled
        );
    }

    #[test]
    #[cfg(unix)]
    fn handoff_rejects_symlinks_and_bounds_history() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let notes = root.join(".senate");
        std::fs::create_dir(&notes).unwrap();
        let path = root.join("history");
        std::fs::write(
            &path,
            format!(
                "{}{}\n",
                r#"{"type":"user","text":"SECRET"}"#,
                " ".repeat(300000)
            ),
        )
        .unwrap();
        std::os::unix::fs::symlink(&path, notes.join("OPEN.md")).unwrap();
        assert!(handoff(root, Some(&path)).is_none());
        std::fs::rename(&notes, root.join("moved")).unwrap();
        std::fs::write(root.join("moved/PROGRESS.md"), "SECRET").unwrap();
        std::os::unix::fs::symlink(root.join("moved"), notes).unwrap();
        assert!(handoff(root, None).is_none());
    }

    #[test]
    fn fallback_projects_accepted_inputs_before_truncating_and_never_nests_handoffs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let mut writer = transcript::Transcript::open(&path).unwrap();
        let host = "[senate · demo · seq 8 · from [senator::kim] · note in thread 2]\n│ 你好";
        writer.prompt(
            host,
            &transcript::Parts {
                origin: PromptOrigin::Host,
                start: 0,
            },
        );
        writer.record(&AcpEvent::AgentMessage {
            text: "a".repeat(1600),
        });
        drop(writer);
        let prior = handoff(dir.path(), Some(&path)).unwrap();
        assert!(prior.len() > 1200);
        let input = "[senate] user literal 测试";
        let mut writer = transcript::Transcript::open(&path).unwrap();
        writer.prompt(
            &format!("{prior}\n\n{input}"),
            &transcript::Parts {
                origin: PromptOrigin::Person,
                start: prior.len() + 2,
            },
        );
        drop(writer);
        let next = handoff(dir.path(), Some(&path)).unwrap();
        assert!(next.contains(&format!("Prompt: {input}")), "{next}");
        assert!(next.contains("Senate demo #8 from [senator::kim]: 你好"));
        assert_eq!(next.matches("This Senate session was restored").count(), 1);
        assert_eq!(next.matches("你好").count(), 1);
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

        let secrets = configured_secret_envs(&paths).unwrap();
        assert!(secrets.contains("WEBHOOK_HMAC_SECRET"));
        assert!(secrets.contains("A2A_BEARER_SECRET"));

        let legacy = paths.home().join("bridge.toml");
        std::fs::rename(paths.senate_toml(), &legacy).unwrap();
        assert_eq!(configured_secret_envs(&paths).unwrap(), secrets);
        #[cfg(unix)]
        {
            std::fs::remove_file(&legacy).unwrap();
            std::os::unix::fs::symlink(paths.home().join("absent"), &legacy).unwrap();
            assert!(filtered_agent_env(&paths).is_err());
            std::fs::remove_file(&legacy).unwrap();
        }
        std::fs::write(legacy, "[broken").unwrap();
        assert!(filtered_agent_env(&paths).is_err());
        std::fs::write(paths.senate_toml(), "[broken").unwrap();
        assert!(filtered_agent_env(&paths).is_err());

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

    #[cfg(unix)]
    #[tokio::test]
    async fn standalone_group_closes_descendant_pipes_after_leader_exit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::new(dir.path().to_owned());
        let (mut child, group) = standalone_child(
            &[
                "/bin/sh".into(),
                "-c".into(),
                "exec 3<&0; /bin/cat <&3 &".into(),
            ],
            &cfg,
        )
        .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = child.stdout.take().unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            assert!(child.wait().await.unwrap().success());
            // Prove the descendant still owns both pipes with the leader gone.
            input.write_all(b"x").await.unwrap();
            assert_eq!(output.read_u8().await.unwrap(), b'x');
            drop(group);
            assert_eq!(output.read(&mut [0]).await.unwrap(), 0);
        })
        .await
        .unwrap();
    }

    #[test]
    fn explicit_session_start_selection_enforces_strict_vs_preferred_resume() {
        let record = state::Record {
            launch: AcpLaunch::default(),
            agent_session: Some("native-123".into()),
            load_session: true,
            agent_name: None,
        };
        for strict in [false, true] {
            assert!(matches!(
                select_session_start(None, strict).unwrap(),
                SessionStart::New
            ));
            assert!(select_session_start(Some(&state::Record::default()), strict).is_err());
        }
        assert!(matches!(
            select_session_start(Some(&record), false).unwrap(),
            SessionStart::PreferResume { session_id } if session_id == "native-123"
        ));
        assert!(matches!(
            select_session_start(Some(&record), true).unwrap(),
            SessionStart::RequireResume { session_id } if session_id == "native-123"
        ));
    }
}
