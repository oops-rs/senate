//! `senate acp`: an Agent Client Protocol agent as a Senate session.
//!
//! The ACP core ([`senate_acp`]) owns the connection to the agent. This
//! harness seats the session on Senate, takes deliveries and remote
//! permission answers on a private socket ([`crate::delivery::acp`]),
//! records the transcript the timeline reads ([`transcript`]), reports
//! waiting permission requests to the daemon, and feeds a front end: the
//! inline terminal UI ([`tui`]), or plain lines without a terminal.
//!
//! Hosted (`senate spawn acp`), the daemon runs this command in a
//! Senate-owned terminal with the session key it chose; restored, it passes
//! `--resume` and the agent's session is reopened with `session/load` when
//! the agent offers it, else a new one starts with a handoff note.

pub mod policy;
pub mod presets;
pub mod state;
pub mod transcript;
pub mod tui;

use std::ffi::OsString;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use senate_acp::{
    AcpCommand, AcpEvent, PermissionOptionKind, PermissionOutcome, PermissionRequest, Policy,
    PromptOrigin, PromptRefused, Resolver,
};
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

/// How `senate acp` was asked to run.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub launch: AcpLaunch,
    /// The session key the daemon chose for a hosted session.
    pub session: Option<String>,
    /// Reopen the session recorded under `session`.
    pub resume: bool,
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

fn with_context(context: Option<String>, text: &str) -> String {
    match context {
        Some(context) => format!("{context}\n\n{text}"),
        None => text.to_owned(),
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
    let earlier = options
        .resume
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
    state::save(paths, &session_id, &record)?;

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

    let policy = Policy {
        mode: launch.permission_mode.unwrap_or_default(),
        trust_senate_tools: launch.trust_senate_tools,
    };
    let policy_label = format!("{} ({})", policy.mode, policy.describe());
    let exe = std::env::current_exe()?;
    let command: Vec<OsString> = launch.command.iter().map(OsString::from).collect();
    let mut spawned = senate_acp::spawn(
        &command,
        senate_acp::Config {
            cwd: cwd.to_path_buf(),
            mcp_servers: vec![json!({
                "name": "senate",
                "command": exe,
                "args": ["mcp", "--acp-session", &session_id],
                "env": [{"name": HOME_ENV, "value": paths.home()}],
            })],
            policy,
            resume: record.agent_session.clone().filter(|_| options.resume),
            client_name: "senate".into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
        },
    )?;
    let handle = spawned.handle.clone();
    let transcript_path = state::transcript_path(paths, &session_id);
    let mut transcript = match transcript_path
        .as_deref()
        .map(transcript::Transcript::open)
        .transpose()
    {
        Ok(transcript) => transcript,
        Err(error) => {
            tracing::warn!(%error, "the ACP transcript cannot be written");
            None
        }
    };
    let registration = Registration {
        paths,
        session_id: &session_id,
        cwd,
        socket: &socket.0,
        transcript: transcript.as_ref().map(|t| t.path().to_path_buf()),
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
    let mut busy = false;
    // Requests waiting for a person, for answers from Senate.
    let mut waiting: std::collections::HashMap<u64, PermissionRequest> = Default::default();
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
                _ = stop => return Ok(()),
                ended = &mut frontend => {
                    return ended.map_err(anyhow::Error::from).and_then(|ended| ended);
                }
                event = spawned.events.recv() => {
                    let Some(event) = event else { return Ok(()) };
                    if let Some(transcript) = &mut transcript {
                        transcript.record(&event);
                    }
                    match &event {
                        AcpEvent::Ready(info) => {
                            record.agent_session = Some(info.session_id.clone());
                            record.load_session = info.load_session;
                            record.agent_name = info.agent_name.clone();
                            if let Err(error) = state::save(paths, &session_id, &record) {
                                tracing::warn!(%error, "recording the ACP session");
                            }
                            let ready = registration.refresh(HookEvent::SessionStart).await?;
                            registered = true;
                            context = ready.context;
                            if options.resume && !info.loaded {
                                let note = handoff(cwd, registration.transcript.as_deref());
                                context = match (context.take(), note) {
                                    (Some(a), Some(b)) => Some(format!("{b}\n\n{a}")),
                                    (a, b) => b.or(a),
                                };
                            }
                            let _ = ui_send.send(tui::Input::Senator(ready.session.agent.to_string()));
                        }
                        AcpEvent::TurnStarted { .. } => busy = true,
                        AcpEvent::TurnEnded { .. } => {
                            busy = false;
                            if let Ok(reply) = registration.refresh(HookEvent::UserPromptSubmit).await {
                                context = reply.context;
                            }
                        }
                        AcpEvent::PermissionRequested { id, request } => {
                            waiting.insert(*id, request.clone());
                            registration.permission(*id, AcpPermissionChange::Opened {
                                summary: crate::host_approval::tool_label(&request.summary()),
                                kind: request.tool_call.kind,
                                input: request.tool_call.raw_input.clone(),
                            });
                        }
                        AcpEvent::PermissionResolved { id, resolver, .. } => {
                            if waiting.remove(id).is_some() && *resolver != Resolver::Policy {
                                registration.permission(*id, AcpPermissionChange::Closed);
                            }
                        }
                        AcpEvent::Closed { .. } => {
                            let _ = ui_send.send(tui::Input::Event(event));
                            // Let the front end show why, then end.
                            let _ = tokio::time::timeout(Duration::from_secs(2), &mut frontend).await;
                            return Ok(());
                        }
                        _ => {}
                    }
                    let _ = ui_send.send(tui::Input::Event(event));
                }
                command = from_ui.recv() => {
                    match command {
                        None | Some(AcpCommand::Shutdown) => return Ok(()),
                        Some(AcpCommand::Prompt { text, origin, reply }) => {
                            if registered
                                && let Ok(reply) = registration.refresh(HookEvent::UserPromptSubmit).await
                                && let Some(new) = reply.context
                            {
                                context = Some(with_context(context.take(), &new));
                            }
                            let text = with_context(context.take(), &text);
                            handle.send(AcpCommand::Prompt { text, origin, reply });
                        }
                        Some(other) => { handle.send(other); }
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
                                let text = with_context(context.take(), &push.text);
                                match handle.prompt(text, PromptOrigin::Senate).await {
                                    Ok(_) => { busy = true; Receipt::Accepted }
                                    Err(PromptRefused::Busy) => Receipt::Busy,
                                    Err(PromptRefused::Closed) => Receipt::Busy,
                                }
                            }
                        }
                        SocketRequest::Answer { answer } => {
                            remote_answer(&handle, &waiting, &session_id, answer).await
                        }
                    };
                    let _ = tokio::time::timeout(LOCAL_TIMEOUT, write_json(stream.get_mut(), &receipt)).await;
                }
            }
        }
    }
    .await;
    handle.send(AcpCommand::Shutdown);
    let _ = tokio::time::timeout(Duration::from_secs(3), spawned.task).await;
    for id in waiting.keys() {
        registration.permission(*id, AcpPermissionChange::Closed);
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
    result
}

async fn remote_answer(
    handle: &senate_acp::AcpHandle,
    waiting: &std::collections::HashMap<u64, PermissionRequest>,
    session_id: &str,
    answer: RemoteAnswer,
) -> Receipt {
    if answer.session_id != session_id {
        return Receipt::WrongSession;
    }
    let Some(request) = waiting.get(&answer.permission) else {
        return Receipt::NotWaiting;
    };
    let outcome = decision_outcome(request, answer.decision);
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
}
