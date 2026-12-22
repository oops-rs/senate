use super::*;
use senate_core::personal::{DispatchReceipt, ReplyChange};
use senate_log::SqliteStore;
use senate_server::Running;

struct Job {
    actor: SenatorName,
    item: EventId,
    root: DispatchReceipt,
}

async fn open(file: &Path, actors: &[SenatorName], enabled: bool) -> anyhow::Result<Running> {
    let alice: Name = "alice".parse()?;
    let bob: Name = "bob".parse()?;
    let mut agents: Vec<_> = actors
        .iter()
        .map(|a| SeatedAgent::new(a.clone(), alice.clone()))
        .collect();
    for lead in ["lead", "next"] {
        agents.push(SeatedAgent::new(lead.parse()?, alice.clone()));
    }
    let roster = RosterConfig {
        speaker: Some("senator::bob".parse().unwrap()),
        secretaries: Default::default(),
        execution_proxies: Default::default(),
        principals: vec![Principal::new(alice.clone()), Principal::new(bob.clone())],
        agents,
    };
    Ok(Server::builder(
        ServerConfig::new(
            roster,
            vec![
                TokenConfig::with_token(alice.clone(), "a"),
                TokenConfig::with_token(bob, "b"),
            ],
        ),
        Arc::new(SqliteStore::open(file).await?),
    )
    .with_administration(Administration::ServicesAndGovernance)
    .local_person(alice)
    .personal_policy(PersonalPolicy {
        enabled,
        ..Default::default()
    })
    .start()
    .await?)
}

async fn send(
    server: &Running,
    shared: &Shared,
    actors: &[SenatorName],
) -> anyhow::Result<Vec<Job>> {
    let desk = server.local_bridge.as_ref().unwrap().personal().unwrap();
    let admin = server.admin().unwrap();
    for actor in actors {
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
    }
    let mut lines = vec![];
    for (n, name) in ["alpha", "beta", "gamma", "sealed"].into_iter().enumerate() {
        let committee: CommitteeId = name.parse()?;
        for seat in ["lead", "next"] {
            admin
                .append(NewEvent::new(
                    committee.clone(),
                    Kind::Note,
                    Address::senator(&seat.parse()?),
                    "ready",
                ))
                .await?;
        }
        admin.set_chair(&committee, "lead".parse()?).await?;
        lines.push(SecretaryGrant {
            id: EventId::new(),
            principal: "alice".parse()?,
            secretary: actors[n % 2].clone(),
            committee,
            chair: "lead".parse()?,
            expires_at: chrono::Utc::now() + chrono::TimeDelta::hours(1),
            max_requests: 1,
            max_children: 1,
        });
    }
    let issued = desk
        .issue(GrantBatch {
            sources: vec![],
            id: EventId::new(),
            confirmed_at: chrono::Utc::now(),
            seen: lines
                .iter()
                .map(|g| (g.committee.clone(), Seq::ZERO))
                .collect(),
            lines: lines.clone(),
        })
        .await?;
    assert!(
        issued
            .lines
            .iter()
            .all(|line| line.line == senate_core::personal::LineState::Issued),
        "{issued:?}"
    );
    let mut jobs = vec![];
    for grant in lines {
        let item = EventId::new();
        let actor = grant.secretary;
        shared
            .api
            .secretary_work(&SecretaryWorkRequest {
                actor: actor.clone(),
                principal: Some("alice".parse()?),
                operation: SecretaryWorkOp::Create {
                    id: item.clone(),
                    title: "review".into(),
                    thread: None,
                },
            })
            .await?;
        let root = desk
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
        jobs.push(Job { actor, item, root });
    }
    Ok(jobs)
}

async fn changes(server: &Running, job: &Job) -> anyhow::Result<()> {
    let admin = server.admin().unwrap();
    let c = &job.root.committee;
    let mut author = Address::senator(&"lead".parse()?);
    for (state, phase) in [
        (StatusState::Processing, "v1"),
        (StatusState::Suspended, "blocked"),
        (StatusState::Active, "v2"),
        (StatusState::Active, "v2"),
        (StatusState::Active, "accept"),
    ] {
        let mut status = StatusPayload::new(state);
        status.phase = Some(phase.into());
        status.awaiting_acceptance = phase == "accept";
        admin
            .append(
                NewEvent::new(c.clone(), Kind::Status, author.clone(), "private status")
                    .in_thread(job.root.root)
                    .with_meta(meta::STATUS, status.value()),
            )
            .await?;
        if state == StatusState::Suspended && c.as_str() == "alpha" {
            let next: SenatorName = "next".parse()?;
            admin.set_chair(c, next.clone()).await?;
            author = Address::senator(&next);
            // Same in-thread note as replace::hand_over_message. It confers no authority.
            admin
                .append(
                    NewEvent::new(
                        c.clone(),
                        Kind::Note,
                        Address::senator(&"bob".parse()?),
                        "handover",
                    )
                    .in_thread(job.root.root)
                    .to(author.clone())
                    .with_meta(meta::HANDED_TO, serde_json::json!(next)),
                )
                .await?;
        }
    }
    admin
        .append(
            NewEvent::new(c.clone(), Kind::Answer, author, "private answer")
                .in_thread(job.root.root),
        )
        .await?;
    Ok(())
}

async fn receive(shared: &Shared, job: &Job, sid: &str) -> anyhow::Result<()> {
    let session = shared.store.session(sid)?.unwrap();
    let selector = SessionSelector {
        session_id: Some(sid.to_owned()),
        claude_pid: None,
    };
    let c = &job.root.committee;
    let denied = c.as_str() == "sealed";
    for kind in [
        ReplyChange::TakenUp,
        ReplyChange::Blocked,
        ReplyChange::Revised,
        ReplyChange::AwaitingAcceptance,
        ReplyChange::Answer,
    ] {
        let reminder = shared.secretary_hook_reminder(&session).await.unwrap();
        let crate::daemon::personal_replies::Reminder::Reply(reply) = &reminder else {
            panic!("unexpected assignment")
        };
        assert_eq!(reply.change, kind);
        assert_eq!(reply.reminder.to, job.actor);
        assert_eq!(reply.reminder.item, job.item);
        assert_eq!((&reply.committee, reply.root), (c, job.root.root));
        let mut context = None;
        let (_, delivery) =
            hook_handoff(shared.include_hook_reminder(&session, reminder, &mut context)).await;
        let text = context.unwrap();
        assert_eq!(text.contains("Thread access unavailable"), denied);
        assert!(!text.contains("private"));
        acknowledge(delivery.unwrap()).await;
        let result = shared
            .on_thread(&selector, Some(c.clone()), job.root.root, false)
            .await;
        if denied {
            assert!(result.is_err());
        } else {
            let thread = result?;
            assert!(thread.events.iter().any(|e| e.body == "private answer"));
            if c.as_str() == "alpha" {
                assert!(
                    thread
                        .events
                        .iter()
                        .any(|e| e.meta.contains_key(meta::HANDED_TO))
                );
                assert_eq!(
                    thread.events.last().unwrap().from,
                    Address::senator(&"next".parse()?)
                );
            }
        }
        println!(
            "{} {c} #{} {kind:?} denied={denied}",
            job.actor, job.root.root
        );
    }
    Ok(())
}

#[tokio::test]
async fn joint_two_secretaries_three_projects_and_withdrawn_private_thread() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let file = home.path().join("control.db");
    let office: CommitteeId = "office".parse()?;
    let ids = ["conference-session", "second-session"];
    let actors = ids.map(|id| agent::session_name(Runtime::Claude, id));
    let jobs = {
        let server = open(&file, &actors, true).await?;
        let shared = machine(home.path(), server.local_bridge.clone().unwrap(), None);
        let (one, host, owner) = hosted_session(home.path(), &shared, &actors[0], &office)?;
        let jobs = send(&server, &shared, &actors).await?;
        assert!(shared.store.begin_hibernation(&one, &host)?);
        drop(owner);
        shared.recover_hibernation()?;
        let paused = shared.store.paused(&actors[0])?.unwrap();
        assert_eq!(paused.phase, Some(crate::ipc::Hibernation::Hibernated));
        // Secretary two is disconnected. Neither has a project binding.
        assert!(shared.store.live_sessions()?.is_empty());
        for job in jobs.iter().rev() {
            changes(&server, job).await?;
        }
        let c = &jobs[3].root.committee;
        assert!(shared.api.events(c, Seq::ZERO, Some(1)).await.is_ok());
        ApiClient::new(&server.base_url(), "b")?
            .set_committee_visibility(
                c,
                &senate_core::api::SetCommitteeVisibility {
                    private: true,
                    members: None,
                    id: EventId::new(),
                },
            )
            .await?;
        assert_eq!(
            shared
                .api
                .events(c, Seq::ZERO, Some(1))
                .await
                .unwrap_err()
                .status(),
            Some(404)
        );
        drop(shared);
        server.shutdown().await?;
        jobs
    };
    for replay in [false, true] {
        let server = open(&file, &actors, false).await?;
        let shared = machine(home.path(), server.local_bridge.clone().unwrap(), None);
        if !replay {
            let paused = shared.store.paused(&actors[0])?.unwrap();
            assert!(shared.store.transition_sleep(&paused, None)?);
        }
        for (actor, id) in actors.iter().zip(ids) {
            let mut row = conference_session(home.path(), actor, &office);
            row.session_id = id.into();
            let session = shared.store.upsert_session(&row)?;
            if !replay {
                for job in jobs.iter().filter(|j| j.actor == *actor) {
                    receive(&shared, job, id).await?;
                }
            }
            assert!(shared.secretary_hook_reminder(&session).await.is_none());
        }
        drop(shared);
        server.shutdown().await?;
    }
    Ok(())
}
