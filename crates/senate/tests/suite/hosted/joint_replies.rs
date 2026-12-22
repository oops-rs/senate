//! A hosted shell replaces the model. The daemon, private router, log,
//! hibernation and restored process are real.
use super::*;
use futures::FutureExt as _;
use senate_bridge::{
    client::{ApiClient, LocalTransport},
    ipc::{HookEvent, HookReply},
};
use senate_core::personal::{
    DispatchCheck, DispatchIntent, GrantBatch, PersonalDesk, PersonalError, PersonalPolicy,
};
use senate_core::secretary_work::{SecretaryGrant, SetSecretarySession};
use senate_core::{Address, EventId, Kind, NewEvent, Principal, RosterConfig, SeatedAgent, Seq};
use senate_server::{Administration, Server, ServerConfig, TokenConfig};
use std::sync::Arc;

struct Allow;
impl DispatchCheck for Allow {
    fn before_send<'a, 'b, 'f>(
        &'a self,
        _: &'b SecretaryGrant,
    ) -> futures::future::BoxFuture<'f, Result<(), PersonalError>>
    where
        'a: 'f,
        'b: 'f,
        Self: 'f,
    {
        async { Ok(()) }.boxed()
    }
}

#[tokio::test]
async fn answer_wakes_original_conversation() -> anyhow::Result<()> {
    // The embedded fixture locates its CLI next to itself. Keep the pair
    // in a private directory, never write to a live installation.
    let exe = std::env::current_exe()?;
    if !exe.ends_with("joint-runner") {
        let dir = tempfile::tempdir()?;
        let runner = dir.path().join("joint-runner");
        std::fs::copy(exe, &runner)?;
        std::os::unix::fs::symlink(BIN, dir.path().join("senate"))?;
        let result = std::process::Command::new(runner)
            // Match senated::WORKER_STACK for embedded server and daemon futures.
            .env("RUST_MIN_STACK", "8388608")
            .args([
                "--exact",
                "hosted::joint_replies::answer_wakes_original_conversation",
                "--nocapture",
            ])
            .status()?;
        assert!(result.success());
        return Ok(());
    }
    Box::pin(run()).await
}

async fn run() -> anyhow::Result<()> {
    let (mut h, project) = HostedClaude::prepare(false, 4).await;
    let alice = h.config.person.clone();
    let chair = path("lead");
    let target: senate_core::CommitteeId = "other".parse()?;
    let roster = RosterConfig {
        speaker: None,
        secretaries: Default::default(),
        execution_proxies: Default::default(),
        principals: vec![Principal::new(alice.clone())],
        agents: vec![SeatedAgent::new(chair.clone(), alice.clone())],
    };
    let server = Server::builder(
        ServerConfig::new(
            roster,
            vec![TokenConfig::with_token(alice.clone(), "fixture")],
        ),
        Arc::new(senate_log::MemoryStore::new()),
    )
    .with_administration(Administration::ServicesAndGovernance)
    .local_person(alice.clone())
    .personal_policy(PersonalPolicy {
        enabled: true,
        ..Default::default()
    })
    .start()
    .await?;
    let admin = server.admin().unwrap();
    for c in [committee(), target.clone()] {
        admin
            .append(NewEvent::new(
                c,
                Kind::Note,
                Address::senator(&chair),
                "ready",
            ))
            .await?;
    }
    admin.set_chair(&target, chair.clone()).await?;
    let bridge = server.local_bridge.clone().unwrap();
    let desk = Arc::new(bridge.personal().unwrap().clone());
    let local: LocalTransport = Arc::new(move |req| {
        let bridge = bridge.clone();
        async move { bridge.send(req).await }.boxed()
    });
    let api = ApiClient::with_local_transport(&server.base_url(), local.clone())?;
    h.config.server_url = server.base_url();
    h.config.hibernation.wake_on_message = true;
    h.daemon = Some(
        senate_bridge::daemon::start_in_process_fixture(
            DaemonOptions {
                paths: h.paths.clone(),
                config: h.config.clone(),
                timing: fast_timing(),
                desktop: None,
            },
            None,
            None,
            local,
            Some(desk.clone()),
        )
        .await?,
    );
    let seat = HostedClaude::spawn(&h, &project, "seat-fixture", HostedModel::default()).await;
    let terminal = call(&h, &HostedClaude::attach_request()).await;
    let mut f = HostedClaude {
        h,
        seat,
        project,
        terminal,
    };
    let actor = f.seat.senator.clone();
    api.set_secretary_session(
        &path("alice"),
        &SetSecretarySession {
            senator: actor.clone(),
            appointed: true,
        },
    )
    .await?;
    let grant = SecretaryGrant {
        id: EventId::new(),
        principal: alice,
        secretary: actor.clone(),
        committee: target.clone(),
        chair: chair.clone(),
        expires_at: chrono::Utc::now() + chrono::TimeDelta::hours(1),
        max_requests: 1,
        max_children: 0,
    };
    desk.issue(GrantBatch {
        sources: vec![],
        id: EventId::new(),
        confirmed_at: chrono::Utc::now(),
        lines: vec![grant.clone()],
        seen: [(target.clone(), Seq::ZERO)].into(),
    })
    .await?;
    let item = EventId::new();
    let receipt = desk
        .dispatch(
            &actor,
            DispatchIntent {
                operation: EventId::new(),
                item: item.clone(),
                grant: grant.id,
                body: "review".into(),
                repeat_of: None,
            },
            Arc::new(Allow),
        )
        .await?;
    assert!(desk.replies(std::slice::from_ref(&actor)).await?.is_empty());
    let (sid, old, _) = f.sleep().await;
    admin
        .append(
            NewEvent::new(
                target,
                Kind::Answer,
                Address::senator(&chair),
                "private wake answer",
            )
            .in_thread(receipt.root),
        )
        .await?;
    let h = &f.h;
    eventually(
        "cross-committee reminder to wake same session",
        common::WAIT,
        || h.store().session(&sid).unwrap().filter(|s| s.is_live()),
    )
    .await;
    f.terminal = call(h, &HostedClaude::attach_request()).await;
    let pid = f.pid();
    assert_ne!(pid, old);
    let inbox = common::FakeInbox::bind(h.dir.path().join("fresh.sock"));
    let mut hook = f.hook(
        &sid,
        HookEvent::SessionStart,
        Some("resume"),
        Some(pid),
        &[pid],
    );
    let Request::SessionHook(report) = &mut hook else {
        unreachable!()
    };
    report.socket = Some(inbox.path.clone());
    let reply: HookReply = call(h, &hook).await;
    assert_eq!(reply.session.agent, actor);
    let messages = eventually("private pointer after wake", common::WAIT, || {
        let all = inbox.messages();
        all.iter()
            .any(|m| m.contains(&item.to_string()))
            .then_some(all)
    })
    .await;
    let pointers: Vec<_> = messages
        .iter()
        .filter(|m| m.contains(&item.to_string()))
        .collect();
    assert_eq!(pointers.len(), 1);
    assert!(pointers[0].contains(&format!("other #{}", receipt.root)));
    assert!(!pointers[0].contains("private wake answer"));
    println!("same secretary resumed, different PID, one pointer without answer text");
    f.h.stop().await;
    server.shutdown().await?;
    Ok(())
}
