use super::*;
use crate::daemon::personal_replies::{acknowledge, hook_handoff};
use senate_core::personal::{DispatchIntent, GrantBatch, PersonalPolicy};
use senate_core::secretary_work::{
    SecretaryGrant, SecretaryWorkOp, SecretaryWorkReply, SecretaryWorkRequest, SetSecretarySession,
};
use senate_core::{Principal, RosterConfig, SeatedAgent};
use senate_server::{Administration, LocalBridge, Server, ServerConfig, TokenConfig};

#[derive(Default)]
struct Pushes(Mutex<Vec<String>>, std::sync::atomic::AtomicBool);

#[async_trait::async_trait]
impl crate::delivery::DeliveryAdapter for Pushes {
    fn name(&self) -> &'static str {
        "personal-reply-fixture"
    }
    fn can_push(&self, _: &Session) -> bool {
        true
    }
    async fn deliver(&self, _: &Session, batch: &Batch) -> DeliveryOutcome {
        assert!(batch.events.is_empty() && batch.committee.is_none());
        if self.1.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return DeliveryOutcome::unavailable("disconnected");
        }
        lock(&self.0).push(batch.text.clone());
        DeliveryOutcome::Injected
    }
}

fn machine(home: &Path, bridge: LocalBridge, pushes: Option<Arc<Pushes>>) -> Arc<Shared> {
    let mut shared = conference_fixture(home);
    let s = Arc::get_mut(&mut shared).unwrap();
    s.personal = Some(Arc::new(bridge.personal().unwrap().clone()));
    s.api = ApiClient::with_local_transport(
        "http://fixture.invalid",
        Arc::new(move |request| {
            let bridge = bridge.clone();
            async move { bridge.send(request).await }.boxed()
        }),
    )
    .unwrap();
    s.ladder = match pushes {
        Some(pushes) => Ladder::new(vec![pushes]),
        None => Ladder::new(vec![]),
    };
    s.timing.push_spacing = Duration::ZERO;
    s.locale = Locale::En;
    s.config.hibernation.wake_on_message = false;
    shared
}

#[tokio::test]
async fn personal_replies_survive_hibernation_push_restart_hook_and_revocation()
-> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let office: CommitteeId = "office".parse()?;
    let project: CommitteeId = "project".parse()?;
    let actor = agent::session_name(Runtime::Claude, "conference-session");
    let chair: SenatorName = "lead".parse()?;
    let alice: Name = "alice".parse()?;
    let roster = RosterConfig {
        speaker: Some("senator::alice".parse().unwrap()),
        secretaries: Default::default(),
        execution_proxies: Default::default(),
        principals: vec![Principal::new(alice.clone())],
        agents: [actor.clone(), chair.clone()]
            .map(|agent| SeatedAgent::new(agent, alice.clone()))
            .into(),
    };
    let server = Server::builder(
        ServerConfig::new(
            roster,
            vec![TokenConfig::with_token(alice.clone(), "test-token")],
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
    admin
        .append(NewEvent::new(
            project.clone(),
            Kind::Note,
            Address::senator(&chair),
            "ready",
        ))
        .await?;
    admin.set_chair(&project, chair.clone()).await?;
    let bridge = server.local_bridge.clone().unwrap();
    let desk = bridge.personal().unwrap();
    let pushes = Arc::new(Pushes::default());
    let shared = machine(home.path(), bridge.clone(), Some(pushes.clone()));
    let (session, host, owner) = hosted_session(home.path(), &shared, &actor, &office)?;
    shared
        .api
        .set_secretary_session(
            &"alice".parse()?,
            &SetSecretarySession {
                senator: actor.clone(),
                appointed: true,
            },
        )
        .await?;
    let item = EventId::new();
    let work = |operation| SecretaryWorkRequest {
        actor: actor.clone(),
        principal: Some("alice".parse().unwrap()),
        operation,
    };
    shared
        .api
        .secretary_work(&work(SecretaryWorkOp::Create {
            id: item.clone(),
            title: "review".into(),
            thread: None,
        }))
        .await?;
    let read = work(SecretaryWorkOp::Read {
        item: item.clone(),
        offset: 0,
    });
    let before = shared.api.secretary_work(&read).await?;
    assert!(matches!(before, SecretaryWorkReply::History { .. }));
    let grant = SecretaryGrant {
        id: EventId::new(),
        principal: alice,
        secretary: actor.clone(),
        committee: project.clone(),
        chair: chair.clone(),
        expires_at: chrono::Utc::now() + chrono::TimeDelta::hours(1),
        max_requests: 1,
        max_children: 1,
    };
    desk.issue(GrantBatch {
        id: EventId::new(),
        confirmed_at: chrono::Utc::now(),
        lines: vec![grant.clone()],
        seen: [(grant.committee.clone(), Seq::ZERO)].into(),
    })
    .await?;
    let receipt = desk
        .dispatch(
            &actor,
            DispatchIntent {
                operation: EventId::new(),
                item: item.clone(),
                grant: grant.id.clone(),
                body: "review".into(),
                repeat_of: None,
            },
            Arc::new(Allow),
        )
        .await?;
    assert!(shared.store.begin_hibernation(&session, &host)?);
    drop(owner);
    shared.recover_hibernation()?;
    let paused = shared.store.paused(&actor)?.unwrap();
    assert_eq!(paused.phase, Some(crate::ipc::Hibernation::Hibernated));
    for (kind, body) in [
        (Kind::Decision, "unanimous conference vote"),
        (Kind::Answer, "private answer for v1"),
        (Kind::Answer, "private second answer"),
    ] {
        admin
            .append(
                NewEvent::new(project.clone(), kind, Address::senator(&chair), body)
                    .in_thread(receipt.root),
            )
            .await?;
    }
    shared
        .push_secretary_reminders(&mut BTreeSet::new())
        .await?;
    assert!(lock(&pushes.0).is_empty());
    assert!(shared.store.transition_sleep(&paused, None)?);
    drop(shared);
    let shared = machine(home.path(), bridge.clone(), Some(pushes.clone()));
    let row = conference_session(home.path(), &actor, &office);
    shared.store.upsert_session(&row)?;
    pushes.1.store(true, std::sync::atomic::Ordering::SeqCst);
    shared
        .push_secretary_reminders(&mut BTreeSet::new())
        .await?;
    assert!(lock(&pushes.0).is_empty());

    shared
        .push_secretary_reminders(&mut BTreeSet::new())
        .await?;
    let pushed = lock(&pushes.0).clone();
    assert_eq!(pushed.len(), 1);
    assert!(pushed[0].contains(&format!("project #{}", receipt.root)));
    assert!(pushed[0].contains(&item.to_string()) && pushed[0].contains("answer"));
    assert!(!pushed[0].contains("private"));
    drop(shared);
    let mut shared = machine(home.path(), bridge.clone(), None);
    let session = shared.store.upsert_session(&row)?;
    let selector = SessionSelector {
        session_id: Some(session.session_id.clone()),
        claude_pid: None,
    };
    let thread = shared
        .on_thread(&selector, Some(project.clone()), receipt.root, false)
        .await?;
    assert!(
        thread
            .events
            .iter()
            .any(|e| e.body == "private second answer")
    );
    let reminder = shared.secretary_hook_reminder(&session).await.unwrap();
    shared
        .api
        .set_committee_visibility(
            &project,
            &senate_core::api::SetCommitteeVisibility {
                private: true,
                members: None,
                id: EventId::new(),
            },
        )
        .await?;
    assert!(
        shared
            .on_thread(&selector, Some(project.clone()), receipt.root, false)
            .await
            .is_err()
    );
    let mut context = None;
    let (_, failed) =
        hook_handoff(shared.include_hook_reminder(&session, reminder, &mut context)).await;
    drop(failed.unwrap()); // IPC write failed, retry on next hook
    let reminder = shared.secretary_hook_reminder(&session).await.unwrap();
    let mut context = None;
    let (_, delivery) =
        hook_handoff(shared.include_hook_reminder(&session, reminder, &mut context)).await;
    acknowledge(delivery.unwrap()).await;
    let text = context.unwrap();
    assert_ne!(text, pushed[0]);
    assert!(text.contains("Thread access unavailable"));
    assert!(text.contains("answer") && !text.contains("private"));
    assert!(shared.secretary_hook_reminder(&session).await.is_none());
    assert_eq!(before, shared.api.secretary_work(&read).await?);
    desk.revoke(&grant.id).await?;
    desk.revoke(&grant.id).await?;
    let events = admin.thread(&project, receipt.root).await?;
    let notes: Vec<_> = events
        .iter()
        .filter(|e| e.meta.contains_key(meta::DELEGATION_REVOKED))
        .collect();
    assert_eq!(notes.len(), 1);
    let note = notes[0];
    shared
        .store
        .seed_cursor(&chair, &project, Seq::ZERO, Seq::ZERO)?;
    for _ in 0..2 {
        shared
            .ingest_one(&chair, note, &Notify::new())
            .await
            .map_err(intake_error)?;
    }
    assert_eq!(shared.store.pending_for(&chair, &project)?.len(), 1);
    assert!(
        !shared
            .personal_revocation_for(&actor, note)
            .await
            .map_err(intake_error)?
    );
    let chair_pushes = Arc::new(ConferencePushes(Mutex::new(Vec::new())));
    Arc::get_mut(&mut shared).unwrap().ladder = Ladder::new(vec![chair_pushes.clone()]);
    let mut seat = conference_session(home.path(), &chair, &project);
    seat.session_id = "lead-session".into();
    shared.store.upsert_session(&seat)?;
    shared.delivery_pass().await?;
    shared.delivery_pass().await?;
    assert_eq!(
        lock(&chair_pushes.0)
            .iter()
            .flatten()
            .map(|e| e.seq)
            .collect::<Vec<_>>(),
        [note.seq]
    );
    server.shutdown().await?;
    Ok(())
}

struct Allow;

#[async_trait::async_trait]
impl senate_core::personal::DispatchCheck for Allow {
    async fn before_send(
        &self,
        _: &SecretaryGrant,
    ) -> Result<(), senate_core::personal::PersonalError> {
        Ok(())
    }
}

mod joint;
