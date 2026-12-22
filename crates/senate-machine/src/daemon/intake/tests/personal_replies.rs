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
    hibernation_case(false).await
}
#[tokio::test]
async fn handover_reaches_a_hibernated_secretary_outside_the_source_committee() -> anyhow::Result<()>
{
    hibernation_case(true).await
}
async fn hibernation_case(handover: bool) -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let office: CommitteeId = "office".parse()?;
    let project: CommitteeId = "project".parse()?;
    let actor = agent::session_name(Runtime::Claude, "conference-session");
    let chair: SenatorName = "lead".parse()?;
    let alice: Name = "alice".parse()?;
    let source = senate_core::handover::HandoverSource {
        machine: "laptop".into(),
        session: "codex-external".parse()?,
    };
    let roster = RosterConfig {
        speaker: Some("senator::alice".parse().unwrap()),
        secretaries: Default::default(),
        execution_proxies: Default::default(),
        principals: vec![Principal::new(alice.clone())],
        agents: [actor.clone(), chair.clone(), source.session.clone()]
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
        sources: if handover {
            vec![source.machine.clone()]
        } else {
            vec![]
        },
        id: EventId::new(),
        confirmed_at: chrono::Utc::now(),
        lines: vec![grant.clone()],
        seen: [(grant.committee.clone(), Seq::ZERO)].into(),
    })
    .await?;
    if handover {
        assert!(shared.store.begin_hibernation(&session, &host)?);
        drop(owner);
        shared.recover_hibernation()?;
        let paused = shared.store.paused(&actor)?.unwrap();
        assert_eq!(paused.phase, Some(crate::ipc::Hibernation::Hibernated));
        admin
            .append(
                NewEvent::new(
                    project.clone(),
                    Kind::Question,
                    Address::senator(&source.session),
                    "plain",
                )
                .to(Address::senator(&actor)),
            )
            .await?;
        assert!(desk.replies(std::slice::from_ref(&actor)).await?.is_empty());
        let saved = desk
            .handover(
                source.clone(),
                project.clone(),
                senate_core::handover::Goal {
                    goal: "review".into(),
                    secretary: actor.clone(),
                    key: "external".into(),
                },
            )
            .await?;
        shared
            .push_secretary_reminders(&mut BTreeSet::new())
            .await?;
        assert!(lock(&pushes.0).is_empty());
        assert!(shared.store.transition_sleep(&paused, None)?);
        drop(shared);
        let shared = machine(home.path(), bridge.clone(), Some(pushes.clone()));
        let row = conference_session(home.path(), &actor, &office);
        shared.store.upsert_session(&row)?;
        shared
            .push_secretary_reminders(&mut BTreeSet::new())
            .await?;
        shared
            .push_secretary_reminders(&mut BTreeSet::new())
            .await?;
        let pushed = lock(&pushes.0).clone();
        assert_eq!(pushed.len(), 1);
        assert!(pushed[0].contains(&saved.digest));
        assert!(pushed[0].contains(&format!("project #{}", saved.thread)));
        let events = admin.thread(&project, saved.thread).await?;
        assert!(events.iter().any(|e| {
            e.meta
                .get(senate_core::handover::STATUS)
                .is_some_and(|m| m["state"] == "delivered")
        }));
        let outsider = SecretaryWorkRequest {
            actor: source.session,
            principal: Some("alice".parse()?),
            operation: SecretaryWorkOp::Read { item, offset: 0 },
        };
        assert!(shared.api.secretary_work(&outsider).await.is_err());
        server.shutdown().await?;
        return Ok(());
    }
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
// A real kernel decision is already in the response when the local transport
// stops. No stream is running. Only the synchronous revoke can reach claim.
#[tokio::test]
async fn personal_lifecycle_at_handoff() -> anyhow::Result<()> {
    for moment in [
        "live",
        "queued",
        "restart",
        "wake",
        "permit",
        "manual",
        "succession",
    ] {
        for child in [false, true] {
            for hook in [false, true] {
                handoff_case(moment, child, hook).await?;
            }
        }
    }
    Ok(())
}

async fn handoff_case(moment: &str, child: bool, hook: bool) -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let project: CommitteeId = "project".parse()?;
    let alice: Name = "alice".parse()?;
    let actor = agent::session_name(Runtime::Claude, "secretary");
    let chair: SenatorName = "lead".parse()?;
    let next: SenatorName = "deputy".parse()?;
    let worker: SenatorName = "worker".parse()?;
    let roster = RosterConfig {
        speaker: Some("senator::alice".parse().unwrap()),
        secretaries: Default::default(),
        execution_proxies: Default::default(),
        principals: vec![Principal::new(alice.clone())],
        agents: [actor.clone(), chair.clone(), next.clone(), worker.clone()]
            .map(|s| SeatedAgent::new(s, alice.clone()))
            .into(),
    };
    let server = Server::builder(
        ServerConfig::new(roster, vec![]),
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
    let bridge = server.local_bridge.clone().unwrap();
    let desk = bridge.personal().unwrap();
    let admin = server.admin().unwrap();
    let mut shared = machine(home.path(), bridge.clone(), None);
    // Heartbeats alone do not select a successor. The first authored
    // event puts the deputy first in the committee chair fold.
    admin
        .append(NewEvent::new(
            project.clone(),
            Kind::Note,
            Address::senator(&next),
            "ready",
        ))
        .await?;
    for seat in [&chair, &next, &worker] {
        shared
            .api
            .heartbeat(
                &project,
                &Heartbeat {
                    agent: seat.clone(),
                    sessions: 1,
                    paused: false,
                    hosted: Some(true),
                    left: false,
                    cursor: Seq::ZERO,
                    branch: None,
                    dir: None,
                },
            )
            .await?;
    }
    admin.set_chair(&project, chair.clone()).await?;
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
    let grant = SecretaryGrant {
        id: EventId::new(),
        principal: alice,
        secretary: actor.clone(),
        committee: project.clone(),
        chair: chair.clone(),
        expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        max_requests: 1,
        max_children: 1,
    };
    desk.issue(GrantBatch {
        sources: vec![],
        id: EventId::new(),
        confirmed_at: chrono::Utc::now(),
        lines: vec![grant.clone()],
        seen: [(project.clone(), Seq::ZERO)].into(),
    })
    .await?;
    let intent = || DispatchIntent {
        operation: EventId::new(),
        item: EventId::new(),
        grant: grant.id.clone(),
        body: "review".into(),
        repeat_of: None,
    };
    let sent = desk.dispatch(&actor, intent(), Arc::new(Allow)).await?;
    assert!(matches!(
        desk.dispatch(&actor, intent(), Arc::new(Allow)).await,
        Err(senate_core::personal::PersonalError::Refused(_))
    ));
    assert_eq!(desk.receipts().await?[0].bound, 1);
    let root = admin.get(&project, sent.root).await?.unwrap();
    let delegate = || {
        api::ThreadOperation::Delegate {
            worker: worker.clone(),
            body: "review child".into(),
        }
        .append_command(
            project.clone(),
            Address::senator(&chair),
            sent.root,
            EventId::new(),
        )
    };
    let task = shared.api.append(&delegate()).await?.event;
    let extra = shared.api.append(&delegate()).await?.event;
    assert!(senate_core::ExecutionAuthPayload::of(&extra).is_none());
    assert!(shared.api.delegation(&project, extra.seq).await?.is_none());
    let agent = if child { &worker } else { &chair };
    let target = if child { task.seq } else { root.seq };
    let mut sleeper = None;
    if moment == "wake" {
        use crate::ipc::Hibernation::Hibernated;
        let (s, id, owner) = hosted_session(home.path(), &shared, agent, &project)?;
        assert!(shared.store.begin_hibernation(&s, &id)?);
        drop(owner);
        shared.store.mark_host_gone(&s.session_id, &id)?;
        let paused = shared.store.paused(agent)?.unwrap();
        assert!(shared.store.transition_sleep(&paused, Some(Hibernated))?);
        sleeper = shared.store.paused(agent)?;
    }
    for (seat, event) in [(&chair, &root), (&worker, &task)] {
        shared.store.enqueue(seat, event)?;
        assert!(shared.api.delegation(&project, event.seq).await?.is_some());
    }
    if moment == "restart" {
        drop(shared);
        shared = machine(home.path(), bridge.clone(), None);
    }
    let pushes = Arc::new(ConferencePushes(Mutex::new(Vec::new())));
    let ready = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let block = moment == "permit";
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let s = Arc::get_mut(&mut shared).unwrap();
    s.ladder = Ladder::new(vec![pushes.clone()]);
    let gate = (
        ready.clone(),
        release.clone(),
        bridge.clone(),
        calls.clone(),
    );
    s.api = ApiClient::with_local_transport(
        "http://fixture.invalid",
        Arc::new(move |request| {
            let (ready, release, bridge, calls) = gate.clone();
            async move {
                let check = request.url().path().ends_with("/delegation");
                let response = bridge.send(request).await?;
                if check && calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 && block {
                    ready.notify_one();
                    release.notified().await;
                }
                Ok(response)
            }
            .boxed()
        }),
    )?;
    let front = Front::new(
        shared.clone(),
        shared.relay.clone(),
        shared.watch.clone(),
        Arc::default(),
    );
    let revoke = || {
        front.personal(crate::ipc::PersonalRequest::Revoke {
            grant: grant.id.clone(),
        })
    };
    if matches!(moment, "queued" | "restart") {
        revoke().await?;
    }
    if moment == "manual" {
        admin.set_chair(&project, next.clone()).await?;
    }
    if moment == "succession" {
        shared
            .api
            .set_committee_seat(
                &project,
                &api::SetCommitteeSeat {
                    senator: chair.clone(),
                    action: senate_core::CommitteeSeatAction::Unseat,
                    id: EventId::new(),
                    acted_by: None,
                    duty: None,
                    keep_alias: false,
                },
            )
            .await?;
    }
    if matches!(moment, "manual" | "succession") {
        let current = shared.api.chair(&project).await?;
        assert_eq!(current.chair, Some(next.clone()), "{moment}");
        let handover = admin
            .get(&project, desk.position(&project).await?)
            .await?
            .unwrap();
        assert!(
            handover.to.contains(&Address::senator(&next)),
            "{moment} {handover:?}"
        );
        assert!(senate_core::ExecutionAuthPayload::of(&handover).is_none());
        for event in [&root, &task] {
            assert!(shared.api.delegation(&project, event.seq).await?.is_none());
            assert_eq!(admin.get(&project, event.seq).await?.unwrap().id, event.id);
        }
    }
    let (session, _owner) = if let Some(paused) = sleeper {
        let item = shared.store.item(agent, &project, target)?.unwrap();
        let (ready, checks) = shared.recheck_batches(vec![item.clone()]).await?;
        assert_eq!(ready.len(), 1);
        assert_eq!(
            checks
                .claim(&shared, vec![item.key()], |keys| Ok(keys.to_vec()))?
                .len(),
            1
        );
        revoke().await?;
        assert!(
            shared
                .store
                .transition_sleep(&paused, Some(crate::ipc::Hibernation::Waking))?
        );
        let (s, _, owner) = hosted_session(home.path(), &shared, agent, &project)?;
        shared.recover_hibernation()?;
        (s, Some(owner))
    } else {
        (
            shared
                .store
                .upsert_session(&conference_session(home.path(), agent, &project))?,
            None,
        )
    };
    let before = calls.load(std::sync::atomic::Ordering::SeqCst);
    let deliver = async {
        if hook {
            shared
                .hook_context(&session, HookEvent::UserPromptSubmit, false, None, None, 0)
                .await
                .unwrap()
                .1
        } else {
            shared.delivery_pass().await.unwrap();
            seqs(&pushes).iter().map(Vec::len).sum()
        }
    };
    tokio::pin!(deliver);
    if block {
        tokio::select! {
            _ = ready.notified()=>{},
            _ = &mut deliver=>panic!("handoff before permit read")
        }
        let receipt = revoke().await?;
        assert_eq!(receipt[0].root_events, [root.id]);
        release.notify_one();
    }
    let starts = deliver.await;
    let reads = calls.load(std::sync::atomic::Ordering::SeqCst);
    println!("moment={moment} child={child} hook={hook} reads={reads} starts={starts}");
    assert_eq!(reads - before, 1);
    assert_eq!(starts, usize::from(moment == "live"));
    if moment == "live" {
        revoke().await?;
    }
    server.shutdown().await?;
    Ok(())
}
