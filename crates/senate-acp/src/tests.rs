#![allow(clippy::unwrap_used)]

use std::time::Duration;

use tokio::sync::mpsc;

use crate::fake::{self, FakeOptions};
use crate::*;

struct Session {
    handle: AcpHandle,
    events: mpsc::UnboundedReceiver<AcpEvent>,
    _dir: tempfile::TempDir,
    cwd: std::path::PathBuf,
}

fn open(mode: PermissionMode, resume: Option<&str>, load_session: bool) -> Session {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let (client, agent) = tokio::io::duplex(64 * 1024);
    let (agent_read, agent_write) = tokio::io::split(agent);
    tokio::spawn(fake::serve(
        agent_read,
        agent_write,
        FakeOptions { load_session },
    ));
    let (read, write) = tokio::io::split(client);
    let spawned = start(
        read,
        write,
        Config {
            cwd: cwd.clone(),
            mcp_servers: Vec::new(),
            policy: Policy::new(mode),
            resume: resume.map(str::to_owned),
            client_name: "test".into(),
            client_version: "0".into(),
        },
        None,
    );
    Session {
        handle: spawned.handle,
        events: spawned.events,
        _dir: dir,
        cwd,
    }
}

impl Session {
    async fn next(&mut self) -> AcpEvent {
        tokio::time::timeout(Duration::from_secs(10), self.events.recv())
            .await
            .expect("an event in time")
            .expect("the session is open")
    }

    /// Events up to and including the one `stop` matches.
    async fn until(&mut self, stop: impl Fn(&AcpEvent) -> bool) -> Vec<AcpEvent> {
        let mut seen = Vec::new();
        loop {
            let event = self.next().await;
            let done = stop(&event);
            seen.push(event);
            if done {
                return seen;
            }
        }
    }

    async fn ready(&mut self) -> SessionInfo {
        let events = self.until(|e| matches!(e, AcpEvent::Ready(_))).await;
        let Some(AcpEvent::Ready(info)) = events.into_iter().last() else {
            unreachable!()
        };
        info
    }

    async fn turn(&mut self, text: &str) -> Vec<AcpEvent> {
        self.handle
            .prompt(text.into(), PromptOrigin::Person)
            .await
            .unwrap();
        self.until(|e| matches!(e, AcpEvent::TurnEnded { .. }))
            .await
    }
}

fn said(events: &[AcpEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            AcpEvent::AgentMessage { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_turn_streams_thoughts_plan_and_message_then_ends() {
    let mut session = open(PermissionMode::Ask, None, true);
    let info = session.ready().await;
    assert_eq!(info.session_id, "fake-1");
    assert!(info.load_session && !info.loaded);
    assert_eq!(info.agent_name.as_deref(), Some("fake-acp"));
    assert_eq!(info.modes.unwrap().available_modes.len(), 2);
    assert_eq!(info.config_options[0].choices().len(), 2);
    let events = session.turn("hello there").await;
    assert!(events.iter().any(|e| matches!(
        e,
        AcpEvent::TurnStarted {
            turn: 1,
            origin: PromptOrigin::Person,
            ..
        }
    )));
    assert!(events.iter().any(|e| matches!(e, AcpEvent::Thought { .. })));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AcpEvent::Plan { entries } if entries.len() == 2))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AcpEvent::Commands { .. }))
    );
    assert_eq!(said(&events), "Hello from fake-acp.");
    assert!(matches!(
        events.last(),
        Some(AcpEvent::TurnEnded {
            turn: 1,
            stop_reason: Some(StopReason::EndTurn),
            error: None
        })
    ));
}

#[tokio::test]
async fn a_second_prompt_is_refused_while_a_turn_runs_and_cancel_ends_it() {
    let mut session = open(PermissionMode::Ask, None, true);
    session.ready().await;
    session
        .handle
        .prompt("wait".into(), PromptOrigin::Senate)
        .await
        .unwrap();
    session
        .until(|e| matches!(e, AcpEvent::AgentMessage { .. }))
        .await;
    assert_eq!(
        session
            .handle
            .prompt("hello".into(), PromptOrigin::Senate)
            .await,
        Err(PromptRefused::Busy)
    );
    session.handle.send(AcpCommand::Cancel);
    let events = session
        .until(|e| matches!(e, AcpEvent::TurnEnded { .. }))
        .await;
    assert!(matches!(
        events.last(),
        Some(AcpEvent::TurnEnded {
            stop_reason: Some(StopReason::Cancelled),
            ..
        })
    ));
    // Idle again.
    assert_eq!(said(&session.turn("ping").await), "echo: ping");
}

#[tokio::test]
async fn ask_mode_waits_for_one_answer_and_refuses_a_second() {
    let mut session = open(PermissionMode::Ask, None, true);
    session.ready().await;
    session
        .handle
        .prompt("permit execute".into(), PromptOrigin::Person)
        .await
        .unwrap();
    let events = session
        .until(|e| matches!(e, AcpEvent::PermissionRequested { .. }))
        .await;
    let Some(AcpEvent::PermissionRequested { id, request }) = events.last().cloned() else {
        unreachable!()
    };
    assert_eq!(request.tool_call.kind, ToolKind::Execute);
    let remote = Resolver::Remote {
        actor: Some("alice".into()),
    };
    assert!(
        session
            .handle
            .resolve(
                id,
                PermissionOutcome::Selected {
                    option_id: "allow".into()
                },
                remote.clone()
            )
            .await
    );
    assert!(
        !session
            .handle
            .resolve(id, PermissionOutcome::Cancelled, Resolver::Local)
            .await
    );
    let events = session
        .until(|e| matches!(e, AcpEvent::TurnEnded { .. }))
        .await;
    assert!(events.iter().any(|e| matches!(e,
        AcpEvent::PermissionResolved { resolver, outcome: PermissionOutcome::Selected { option_id }, .. }
            if *resolver == remote && option_id == "allow")));
    assert_eq!(said(&events), "permission: allow");
}

#[tokio::test]
async fn policies_answer_without_asking() {
    let mut session = open(PermissionMode::AutoEdits, None, true);
    session.ready().await;
    let events = session.turn("permit edit").await;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AcpEvent::PermissionRequested { .. }))
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AcpEvent::PermissionResolved {
            resolver: Resolver::Policy,
            ..
        }
    )));
    assert_eq!(said(&events), "permission: allow");

    let mut session = open(PermissionMode::ReadOnly, None, true);
    session.ready().await;
    assert_eq!(
        said(&session.turn("permit execute").await),
        "permission: reject"
    );
    assert!(said(&session.turn("files a.txt").await).starts_with("write refused"));
    assert!(said(&session.turn("run echo hi").await).starts_with("run refused"));
}

#[tokio::test]
async fn cancelling_answers_a_waiting_permission_as_cancelled() {
    let mut session = open(PermissionMode::Ask, None, true);
    session.ready().await;
    session
        .handle
        .prompt("permit execute".into(), PromptOrigin::Person)
        .await
        .unwrap();
    session
        .until(|e| matches!(e, AcpEvent::PermissionRequested { .. }))
        .await;
    session.handle.send(AcpCommand::Cancel);
    let events = session
        .until(|e| matches!(e, AcpEvent::TurnEnded { .. }))
        .await;
    assert!(events.iter().any(|e| matches!(
        e,
        AcpEvent::PermissionResolved {
            resolver: Resolver::TurnCancelled,
            outcome: PermissionOutcome::Cancelled,
            ..
        }
    )));
    assert_eq!(said(&events), "permission: cancelled");
}

#[tokio::test]
async fn the_client_serves_files_and_terminals() {
    let mut session = open(PermissionMode::AutoEdits, None, true);
    session.ready().await;
    assert_eq!(
        said(&session.turn("files notes.txt").await),
        "read back: written by fake-acp"
    );
    assert_eq!(
        std::fs::read_to_string(session.cwd.join("notes.txt")).unwrap(),
        "written by fake-acp\n"
    );
    let events = session.turn("run echo from-terminal").await;
    assert_eq!(said(&events), "ran: from-terminal (exit 0)");
    assert!(events.iter().any(|e| matches!(e,
        AcpEvent::ToolCallUpdate(call) if call.status == ToolStatus::Completed && call.text() == "from-terminal")));
}

#[tokio::test]
async fn modes_and_config_options_change_through_commands() {
    let mut session = open(PermissionMode::Ask, None, true);
    session.ready().await;
    session.handle.send(AcpCommand::SetMode {
        mode_id: "plan".into(),
    });
    session
        .until(|e| matches!(e, AcpEvent::ModeChanged { mode_id } if mode_id == "plan"))
        .await;
    session.handle.send(AcpCommand::SetConfigOption {
        config_id: "model".into(),
        value: "deep".into(),
    });
    let events = session
        .until(|e| matches!(e, AcpEvent::ConfigOptions { .. }))
        .await;
    let Some(AcpEvent::ConfigOptions { options }) = events.last() else {
        unreachable!()
    };
    assert_eq!(options[0].current(), Some("deep"));
}

#[tokio::test]
async fn resume_loads_when_the_agent_can_and_falls_back_to_new_when_not() {
    let mut session = open(PermissionMode::Ask, Some("fake-old"), true);
    let events = session.until(|e| matches!(e, AcpEvent::Ready(_))).await;
    assert!(matches!(events[0], AcpEvent::Replaying));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AcpEvent::AgentMessage { text } if text == "(replayed fake-old)"))
    );
    let Some(AcpEvent::Ready(info)) = events.last() else {
        unreachable!()
    };
    assert!(info.loaded);
    assert_eq!(info.session_id, "fake-old");

    let mut session = open(PermissionMode::Ask, Some("fake-old"), false);
    let events = session.until(|e| matches!(e, AcpEvent::Ready(_))).await;
    assert!(!events.iter().any(|e| matches!(e, AcpEvent::Replaying)));
    let Some(AcpEvent::Ready(info)) = events.last() else {
        unreachable!()
    };
    assert!(!info.loaded && !info.load_session);
    assert_eq!(info.session_id, "fake-1");
}

#[tokio::test]
async fn shutdown_closes_the_event_stream() {
    let mut session = open(PermissionMode::Ask, None, true);
    session.ready().await;
    session.handle.send(AcpCommand::Shutdown);
    let events = session
        .until(|e| matches!(e, AcpEvent::Closed { .. }))
        .await;
    assert!(matches!(
        events.last(),
        Some(AcpEvent::Closed { error: None })
    ));
    assert_eq!(
        session
            .handle
            .prompt("hello".into(), PromptOrigin::Person)
            .await,
        Err(PromptRefused::Closed)
    );
}
