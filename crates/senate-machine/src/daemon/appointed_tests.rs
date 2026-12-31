//! Synthetic local Speaker and workers. No terminal, login keychain or live model.
use super::machines::tests::test_front_configured;
use super::*;
use senate_core::{Administration, ExecutionAuthPayload, Principal, RosterConfig, SeatedAgent};

pub(super) fn agent(id: &str) -> SenatorName {
    id.parse().unwrap()
}
pub(super) fn project() -> CommitteeId {
    "studio".parse().unwrap()
}
fn assignment() -> NewEvent {
    NewEvent::new(
        project(),
        Kind::Request,
        Address::senator(&agent("lead")),
        "compile",
    )
    .to(Address::senator(&agent("worker")))
}

pub(super) async fn rig(
    home: &std::path::Path,
    store: Arc<senate_log::MemoryStore>,
) -> (senate_server::Running, Front) {
    rig_counted(home, store, Arc::default(), "alice", false).await
}

pub(super) async fn rig_counted(
    home: &std::path::Path,
    store: Arc<senate_log::MemoryStore>,
    reads: Arc<std::sync::atomic::AtomicUsize>,
    speaker: &str,
    second_owner: bool,
) -> (senate_server::Running, Front) {
    rig_under(home, store, reads, speaker, second_owner, None).await
}

/// [`rig_counted`], as a child of the Senate `parent` if one is given.
pub(super) async fn rig_under(
    home: &std::path::Path,
    store: Arc<senate_log::MemoryStore>,
    reads: Arc<std::sync::atomic::AtomicUsize>,
    speaker: &str,
    second_owner: bool,
    parent: Option<&str>,
) -> (senate_server::Running, Front) {
    senate_keystore::keychain::use_fake();
    let alice: senate_core::Name = "alice".parse().unwrap();
    let mut roster = RosterConfig {
        principals: vec![Principal::new(alice.clone())],
        speaker: Some(agent(speaker).into()),
        agents: ["lead", "next", "worker"]
            .map(|a| SeatedAgent::new(agent(a), alice.clone()))
            .into(),
        ..Default::default()
    };
    if second_owner {
        let bob: senate_core::Name = "bob".parse().unwrap();
        roster.principals.push(Principal::new(bob.clone()));
        roster.agents.push(SeatedAgent::new(agent("foreign"), bob));
    }
    if let Some(parent) = parent {
        roster.speaker = Some(format!("{parent}::senator::{speaker}").parse().unwrap());
    }
    let mut server_config = senate_server::ServerConfig::new(roster, vec![]);
    server_config.parent = parent.map(|parent| parent.parse().unwrap());
    let server = senate_server::Server::builder(server_config, store)
        .local_person(alice)
        .with_administration(Administration::ServicesAndGovernance)
        .start()
        .await
        .unwrap();
    let routes = server.local_bridge.clone().unwrap();
    let desk = routes.personal().unwrap().clone();
    let fail_once = AtomicBool::new(true);
    let local: crate::client::LocalTransport = Arc::new(move |request, in_person| {
        let text = request
            .body()
            .and_then(|b| b.as_bytes())
            .map(String::from_utf8_lossy)
            .unwrap_or_default();
        if let Ok(pair) = CF_HOLD.try_with(Clone::clone)
            && (text.contains(pair.0) || request.url().path() == pair.0)
        {
            let routes = routes.clone();
            return Box::pin(async move {
                pair.1.notify_one();
                pair.2.notified().await;
                routes.send(request, in_person).await
            });
        }
        if let Ok((what, tries)) = AWAY.try_with(Clone::clone)
            && text.contains(what)
        {
            tries.fetch_add(1, Ordering::SeqCst);
            return Box::pin(async {
                Ok(http::Response::builder()
                    .status(503)
                    .body(String::new())
                    .unwrap()
                    .into())
            });
        }
        if text.contains("fixture-refuse") {
            return Box::pin(async {
                Ok(http::Response::builder()
                    .status(409)
                    .body(String::new())
                    .unwrap()
                    .into())
            });
        }
        if text.contains("reject-too-large") {
            return Box::pin(async {
                Ok(http::Response::builder()
                    .status(413)
                    .body(String::new())
                    .unwrap()
                    .into())
            });
        }
        if text.contains("lost-after-commit") && fail_once.swap(false, Ordering::SeqCst) {
            let routes = routes.clone();
            return Box::pin(async move {
                let response = routes.send(request, in_person).await?;
                assert!(response.status().is_success());
                Ok(http::Response::builder()
                    .status(503)
                    .body(String::new())
                    .unwrap()
                    .into())
            });
        }
        if request
            .body()
            .and_then(|b| b.as_bytes())
            .is_some_and(|b| String::from_utf8_lossy(b).contains("fixture-first-task"))
            && fail_once.swap(false, Ordering::SeqCst)
        {
            return Box::pin(async {
                Ok(http::Response::builder()
                    .status(503)
                    .body(String::new())
                    .unwrap()
                    .into())
            });
        }
        if request.method().as_str() == "GET" || request.url().path().contains("/handoffs") {
            reads.fetch_add(1, Ordering::SeqCst);
        }
        let routes = routes.clone();
        Box::pin(async move { routes.send(request, in_person).await })
    });
    let front = test_front_configured(home, "studio", Some(local), |common, config| {
        #[cfg(unix)]
        {
            common.scope_fixture = true;
            #[cfg(target_os = "macos")]
            {
                common.protected_hosting = true;
            }
            common.host_binary = super::machines::tests::fixture_binary(home).unwrap();
            common.companion_config.claude_bin = std::env::current_exe().unwrap();
        }
        config.token.clear();
        config.uplink = parent.map(|_| crate::config::Uplink {
            url: "http://127.0.0.1:1".into(),
            token: "above".into(),
        });
        common.personal = Some(Arc::new(desk));
    })
    .await;
    let (service, _listener) = crate::remote::Service::for_test(&home.join("remote"))
        .await
        .unwrap();
    front.publish_remote(service);
    let shared = front.primary();
    shared.verified_me().await.unwrap();
    for a in ["lead", "next", "worker"] {
        shared
            .api
            .heartbeat(
                &project(),
                &senate_core::api::Heartbeat {
                    dir: None,
                    branch: None,
                    hosted: None,
                    paused: false,
                    agent: agent(a),
                    sessions: 1,
                    cursor: Seq::ZERO,
                    left: false,
                },
            )
            .await
            .unwrap();
    }
    (server, front)
}

pub(super) async fn enable(front: &Front) {
    enable_with(front, true).await;
}
async fn enable_with(front: &Front, verified: bool) {
    let reviewed = front.chair_review().await.unwrap();
    let reply = front
        .confirmed_chair_action(
            verified,
            &Request::Personal(ipc::PersonalRequest::EnableChairs { reviewed }),
        )
        .await
        .unwrap();
    assert!(reply.ok, "{:?}", reply.error);
    assert_eq!(reply.result, Some(serde_json::json!([])));
}

/// A parent never reads this log, so having one does not keep the person
/// from enabling chairs. A child Senate still does.
#[tokio::test]
async fn chairs_are_enabled_under_a_parent_but_not_over_a_child() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig_under(
        dir.path(),
        Arc::default(),
        Arc::default(),
        "alice",
        false,
        Some("/acme"),
    )
    .await;
    let shared = front.primary();
    assert!(shared.uplink.is_some());
    let child = senate_core::ChildSenate::new("below".parse().unwrap(), agent("alice"));
    lock(&shared.children).push(child);
    let refused = shared.personal_readers_ready(Reads::Appointed);
    let refused = refused.unwrap_err().message;
    assert!(refused.contains("child Senate"), "{refused}");
    assert!(!refused.contains("Upgrade"), "{refused}");
    lock(&shared.children).clear();
    enable(&front).await;
    assert!(front.chair_review().await.unwrap().enabled);

    // The chair's own request to a worker carries its authority. The same
    // one brought down from the parent, as the uplink writes it, does not,
    // and one that claims the chair's authority is refused.
    let term = appoint(shared, "lead").await;
    let own = shared.api.append(&assignment()).await.unwrap().event;
    assert_eq!(senate_core::delegation::grant_id(&own), Some(term));
    let mut down = assignment();
    down.from = Address::Committee;
    let origin = senate_core::Origin {
        locator: "/acme::project::speaker".parse().unwrap(),
        thread: Seq(1),
    };
    down = down.with_meta(meta::ORIGIN, origin.value());
    let admin = server.admin().unwrap();
    let stored = admin.append(down.clone()).await.unwrap().event;
    assert_eq!(senate_core::delegation::grant_id(&stored), None);
    let permit = shared.api.delegation(&project(), stored.seq).await.unwrap();
    assert!(permit.is_none());
    down.id = EventId::new();
    down.meta.extend(own.meta.clone());
    let refused = admin.append(down).await.unwrap_err().to_string();
    assert!(refused.contains("only the server stamps"), "{refused}");
    server.shutdown().await.unwrap();
}

pub(super) async fn appoint(shared: &Shared, name: &str) -> EventId {
    let _lock = shared.chair_change(&project()).await;
    shared
        .appoint_current(
            &project(),
            &agent(name),
            ChairDecision::Person { verified: true },
        )
        .await
        .unwrap()
        .appointment()
        .unwrap()
        .id
        .clone()
}

#[tokio::test]
async fn appointed_requests_use_live_permits_across_restart_and_return() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(senate_log::MemoryStore::new());
    let (server, front) = rig(dir.path(), store.clone()).await;
    let shared = front.primary();
    let c = project();
    assert!(!front.requires_appointed_reader());
    assert!(
        shared
            .verified_chair_info(&c)
            .await
            .unwrap()
            .appointment()
            .is_none()
    );
    let info = shared
        .on_set_chair(
            &SessionSelector::default(),
            Some(c.clone()),
            agent("lead"),
            None,
        )
        .await
        .unwrap();
    assert!(info.appointment().is_none());
    assert!(
        ExecutionAuthPayload::of(&shared.api.append(&assignment()).await.unwrap().event).is_none()
    );
    enable(&front).await;
    let term = shared
        .verified_chair_info(&c)
        .await
        .unwrap()
        .appointment()
        .unwrap()
        .clone();
    assert_eq!(term.by, agent("alice"));
    let selector = SessionSelector {
        session_id: Some("lead".into()),
        claude_pid: None,
    };
    assert!(
        front
            .confirmed_chair_action(
                true,
                &Request::SetChair {
                    session: selector,
                    committee: Some(c.clone()),
                    senator: agent("next")
                }
            )
            .await
            .is_none()
    );
    let mut work = Vec::new();
    for _ in 0..3 {
        let event = shared.api.append(&assignment()).await.unwrap().event;
        assert_eq!(
            senate_core::delegation::grant_id(&event),
            Some(term.id.clone())
        );
        let permit = shared.api.delegation(&c, event.seq).await.unwrap().unwrap();
        assert!(permit.allows(&event, &agent("worker"), &shared.config.person));
        work.push(event);
    }
    shared
        .store
        .record_worker("fixture", &c, &agent("worker"), &term.id)
        .unwrap();
    appoint(shared, "next").await;
    assert!(shared.check_appointment(&c, Some(&term.id)).await.is_err());
    assert_ne!(appoint(shared, "lead").await, term.id);
    drop(front);
    server.shutdown().await.unwrap();
    let (server, front) = rig(dir.path(), store).await;
    assert!(front.requires_appointed_reader());
    let shared = front.primary();
    let saved = shared
        .store
        .worker_term("fixture", &c, &agent("worker"))
        .unwrap()
        .unwrap();
    assert_eq!(saved, term.id);
    assert!(shared.check_appointment(&c, Some(&saved)).await.is_err());
    for e in work {
        assert!(shared.api.delegation(&c, e.seq).await.unwrap().is_none());
    }
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn appointed_first_come_and_coordination_chairs_cannot_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    enable(&front).await;
    let shared = front.primary();
    for explicit in [false, true] {
        if explicit {
            shared
                .on_set_chair(
                    &SessionSelector::default(),
                    Some(project()),
                    agent("lead"),
                    None,
                )
                .await
                .unwrap();
        }
        assert!(
            shared
                .verified_chair_info(&project())
                .await
                .unwrap()
                .appointment()
                .is_none()
        );
        assert!(
            ExecutionAuthPayload::of(&shared.api.append(&assignment()).await.unwrap().event)
                .is_none()
        );
    }
    let term = appoint(shared, "lead").await;
    shared
        .set_committee_seat(
            &project(),
            &senate_core::api::SetCommitteeSeat {
                senator: agent("lead"),
                action: senate_core::CommitteeSeatAction::Unseat,
                id: EventId::new(),
                acted_by: None,
                duty: None,
                keep_alias: false,
            },
        )
        .await
        .unwrap();
    assert!(
        shared
            .check_appointment(&project(), Some(&term))
            .await
            .is_err()
    );
    assert!(
        ipc::chair_authority(
            &shared.verified_chair_info(&project()).await.unwrap(),
            Locale::En
        )
        .contains("No chair")
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn appointed_stale_first_commit_must_not_acquire_a_second_term() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    enable(&front).await;
    let shared = front.primary();
    let first = appoint(shared, "lead").await;
    let pending = assignment().with_meta(meta::EXPECTED_APPOINTMENT, serde_json::json!(first));
    appoint(shared, "next").await;
    assert_ne!(appoint(shared, "lead").await, first);
    assert!(shared.api.append(&pending).await.is_err());
    assert!(
        shared
            .api
            .events(&project(), Seq::ZERO, Some(128))
            .await
            .unwrap()
            .events
            .iter()
            .all(|event| event["id"] != serde_json::json!(pending.id))
    );
    server.shutdown().await.unwrap();
}

async fn appointment_request(shared: &Shared, name: &str) -> senate_core::api::AppointChair {
    senate_core::api::AppointChair {
        id: EventId::new(),
        committee: project(),
        senator: agent(name),
        acted_by: None,
        unverified: false,
        expected: Some(
            shared
                .verified_chair_info(&project())
                .await
                .unwrap()
                .state(),
        ),
    }
}

#[tokio::test]
async fn appointed_review_must_not_overwrite_a_later_change() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    enable(&front).await;
    let shared = front.primary();
    let reviewed = appointment_request(shared, "lead").await;
    appoint(shared, "next").await;
    let _guard = shared.chair_change(&project()).await;
    assert_eq!(
        shared.submit_appointment(reviewed).await.unwrap_err().code,
        senate_core::api::code::STATE_CHANGED
    );
    assert_eq!(
        shared.verified_chair_info(&project()).await.unwrap().chair,
        Some(agent("next"))
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn appointed_lost_reply_retry_after_removal_keeps_the_chair_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    enable(&front).await;
    let shared = front.primary();
    let request = appointment_request(shared, "lead").await;
    let _guard = shared.chair_change(&project()).await;
    let first = shared.submit_appointment(request.clone()).await.unwrap();
    shared
        .api
        .set_committee_seat(
            &project(),
            &senate_core::api::SetCommitteeSeat {
                senator: agent("lead"),
                action: senate_core::CommitteeSeatAction::Unseat,
                id: EventId::new(),
                acted_by: None,
                duty: None,
                keep_alias: false,
            },
        )
        .await
        .unwrap();
    let retry = shared.submit_appointment(request).await.unwrap();
    assert_eq!(retry.appointment.id, first.appointment.id);
    assert!(retry.chair.appointment().is_none());
    assert_ne!(retry.chair.chair, Some(agent("lead")));
    server.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn appointed_host_launch_and_two_followups_need_no_person() -> anyhow::Result<()> {
    let dir = crate::testenv::short_tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let shared = front.primary();
    enable(&front).await;
    let term = appoint(shared, "lead").await;
    let c = project();
    let caller = |name: &str| ipc::RemoteSpawnCaller::Session {
        senator: agent(name),
        committee: Some(c.clone()),
        managed_acp: false,
    };
    let selector = SessionSelector::default();
    assert!(
        shared
            .authorize_spawn(&selector, Some(&caller("worker")))
            .await
            .is_err()
    );
    let auth = shared
        .authorize_spawn(&selector, Some(&caller("lead")))
        .await?;
    assert_eq!(auth.appointment.as_ref(), Some(&term));
    assert!(auth.check_target(&"other".parse().unwrap(), false).is_err());
    let input = first_task_input(dir.path())?;
    let id = ipc::new_spawn_attempt_id();
    let failed = shared
        .on_spawn_attempt(&selector, Some(&caller("lead")), input.clone(), &id)
        .await
        .unwrap_err();
    assert!(
        failed.message.contains("started, but its prompt"),
        "{failed:?}"
    );
    let pending: serde_json::Value =
        serde_json::from_str(&shared.store.spawn_attempt(&id)?.unwrap())?;
    let reply = shared
        .on_spawn_attempt(&selector, Some(&caller("lead")), input.clone(), &id)
        .await?;
    assert_eq!(
        shared
            .store
            .worker_term(&reply.session_id, &c, &reply.senator)?
            .as_ref(),
        Some(&term)
    );
    assert_eq!(pending["phase"]["Created"]["session_id"], reply.session_id);
    assert_eq!(
        pending["task"],
        serde_json::json!(shared.fetch_event(&c, reply.request.unwrap()).await?.id)
    );
    // Crash after posting but before saving the first task receipt.
    let saved = shared.store.spawn_attempt(&id)?.unwrap();
    let mut pending: serde_json::Value = serde_json::from_str(&saved)?;
    pending["phase"]["Created"]["request"] = serde_json::Value::Null;
    assert!(
        shared
            .store
            .advance_spawn_attempt(&id, &saved, &pending.to_string())?
    );
    let repeated = shared
        .on_spawn_attempt(&selector, Some(&caller("lead")), input.clone(), &id)
        .await?;
    assert_eq!(repeated.session_id, reply.session_id);
    assert_eq!(repeated.request, reply.request);
    let chair_selector = SessionSelector {
        session_id: Some("lead".into()),
        claude_pid: None,
    };
    shared.store.upsert_session(&crate::state::SessionUpsert {
        session_id: "lead".into(),
        cwd: dir.path().into(),
        git_root: None,
        branch: None,
        inferred_committee: None,
        socket: None,
        token: None,
        claude_pid: None,
        transcript_path: None,
        ancestor_pids: vec![],
        runtime: Runtime::Claude,
        agent: agent("lead"),
        agent_source: crate::agent::AgentSource::Session,
    })?;
    shared.store.join_session("lead", &c)?;
    let followup = |body: &str| super::committee_ops::AskMessage {
        to: vec![Address::senator(&reply.senator)],
        body: body.into(),
        refs: None,
        id: None,
        request: true,
        thread: reply.request,
    };
    let mut requests = vec![reply.request.unwrap()];
    for body in ["second", "third"] {
        requests.push(shared.on_ask(&chair_selector, followup(body)).await?.seq);
    }
    for seq in requests {
        let event = shared.fetch_event(&c, seq).await?;
        assert_eq!(
            event.meta.get(meta::EXPECTED_APPOINTMENT),
            Some(&serde_json::json!(term))
        );
        assert_eq!(
            senate_core::delegation::grant_id(&event),
            Some(term.clone())
        );
        assert!(shared.api.delegation(&c, seq).await?.unwrap().allows(
            &event,
            &reply.senator,
            &shared.config.person
        ));
    }
    appoint(shared, "next").await;
    let returned = appoint(shared, "lead").await;
    let late = shared.on_ask(&chair_selector, followup("late")).await?;
    assert_eq!(
        senate_core::delegation::grant_id(&shared.fetch_event(&c, late.seq).await?),
        Some(returned)
    );
    let original = shared.fetch_event(&c, reply.request.unwrap()).await?;
    assert!(
        !shared
            .api
            .delegation(&c, reply.request.unwrap())
            .await?
            .is_some_and(|permit| permit.allows(&original, &reply.senator, &shared.config.person))
    );
    assert!(
        shared
            .on_spawn_attempt(&selector, Some(&caller("lead")), input, &id)
            .await
            .is_err()
    );
    server.shutdown().await?;
    Ok(())
}

/// Nine workers for eight places. The ninth starts from the queue, its
/// first task is refused once, and the next poll posts it exactly once. A
/// chair who left in between never posts it.
#[cfg(unix)]
#[tokio::test]
async fn appointed_queue_posts_the_first_task_once() -> anyhow::Result<()> {
    for replaced in [false, true] {
        let dir = crate::testenv::short_tempdir()?;
        let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
        let shared = front.primary();
        enable(&front).await;
        let term = appoint(shared, "lead").await;
        let c = project();
        let caller = ipc::RemoteSpawnCaller::Session {
            senator: agent("lead"),
            committee: Some(c.clone()),
            managed_acp: false,
        };
        let repo = dir.path().join("repo");
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .arg(&repo)
                .status()?
                .success()
        );
        let file = Paths::new(dir.path()).senate_toml();
        let config = std::fs::read_to_string(&file)?;
        std::fs::write(
            &file,
            format!(
                "{config}\nallow_agent_spawn_from = [\"studio\"]\n[worktrees]\ntrusted_repos = [{repo:?}]\n"
            ),
        )?;
        let input = super::host_policy::SpawnInput {
            runtime: Some(ipc::HostedRuntime::Claude),
            profile: None,
            committee: c.clone(),
            alias: None,
            duty: None,
            cwd: repo.into(),
            chair: false,
            secretary: false,
            prompt: Some("fixture-first-task".into()),
            model: Default::default(),
        };
        let mut held = Vec::new();
        for i in 0..8 {
            held.push(
                shared
                    .reserve_worker(&c, &i.to_string(), "lead".into(), workers::Source::Agent)
                    .await?,
            );
        }
        let id = ipc::new_spawn_attempt_id();
        let waiting = shared
            .on_spawn_attempt(&SessionSelector::default(), Some(&caller), input, &id)
            .await
            .unwrap_err();
        assert_eq!(waiting.code, "worker_waiting", "{waiting:?}");
        let record = || -> anyhow::Result<serde_json::Value> {
            Ok(serde_json::from_str(
                &shared.store.spawn_attempt(&id)?.unwrap(),
            )?)
        };
        assert_eq!(record()?["appointment"], serde_json::json!(term));
        drop(held);
        Box::pin(shared.drain_workers()).await?;
        let started = record()?;
        let worker = started["phase"]["Created"]["senator"].clone();
        assert!(worker.is_string(), "{started}");
        assert!(
            started["phase"]["Created"]["request"].is_null(),
            "{started}"
        );
        if replaced {
            appoint(shared, "next").await;
            appoint(shared, "lead").await;
        }
        for _ in 0..2 {
            Box::pin(shared.drain_workers()).await?;
        }
        assert_eq!(record()?["phase"]["Created"]["senator"], worker);
        let page = shared.api.events(&c, Seq::ZERO, None).await?;
        let events: Vec<Event> = page
            .events
            .iter()
            .map(|e| serde_json::from_value(e.clone()))
            .collect::<Result<_, _>>()?;
        let count = |text: &str| events.iter().filter(|e| e.body.contains(text)).count();
        assert_eq!(
            count("fixture-first-task"),
            usize::from(!replaced),
            "{events:#?} {}",
            record()?
        );
        assert_eq!(count("first task was not sent"), usize::from(replaced));
        if !replaced {
            let event = events
                .iter()
                .find(|e| e.body == "fixture-first-task")
                .unwrap();
            assert_eq!(started["task"], serde_json::json!(event.id));
            assert_eq!(senate_core::delegation::grant_id(event), Some(term.clone()));
        }
        server.shutdown().await?;
    }
    Ok(())
}

/// A worker that waited for a place and then failed to start is dropped. Its
/// asker is told why, and the queue does not start it again.
#[cfg(unix)]
#[tokio::test]
async fn a_queued_launch_that_was_undone_is_dropped_with_a_word() -> anyhow::Result<()> {
    let dir = crate::testenv::short_tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let shared = front.primary();
    enable(&front).await;
    appoint(shared, "lead").await;
    let c = project();
    let caller = ipc::RemoteSpawnCaller::Session {
        senator: agent("lead"),
        committee: Some(c.clone()),
        managed_acp: false,
    };
    let mut input = first_task_input(dir.path())?;
    input.duty = None;
    let file = Paths::new(dir.path()).senate_toml();
    let config = std::fs::read_to_string(&file)?;
    let allowed = "allow_agent_spawn_from = [\"studio\"]\n[worktrees]";
    std::fs::write(&file, config.replace("[worktrees]", allowed))?;
    let every_place = async || -> Result<Vec<_>, IpcError> {
        let mut held = Vec::new();
        for i in 0..8 {
            let id = i.to_string();
            let place = shared.reserve_worker(&c, &id, "lead".into(), workers::Source::Agent);
            held.push(place.await?);
        }
        Ok(held)
    };
    let held = every_place().await?;
    let id = ipc::new_spawn_attempt_id();
    let nobody = SessionSelector::default();
    let waiting = Box::pin(shared.on_spawn_attempt(&nobody, Some(&caller), input, &id));
    assert_eq!(waiting.await.unwrap_err().code, "worker_waiting");
    drop(held);
    // The server is away for a moment: before it began, the launch would
    // only have waited for it.
    let tries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for _ in 0..3 {
        let away = (" spawned ", tries.clone());
        let round = AWAY.scope(away, Box::pin(shared.drain_workers()));
        round.await?;
    }
    assert_eq!(tries.load(Ordering::SeqCst), 1);
    let saved: serde_json::Value =
        serde_json::from_str(&shared.store.spawn_attempt(&id)?.unwrap())?;
    assert_eq!(saved["phase"], "Withdrawn");
    assert!(shared.store.hosted_sessions()?.is_empty());
    // Its place is free, and it is not in the queue any more.
    assert_eq!(every_place().await?.len(), 8);
    let page = shared.api.events(&c, Seq::ZERO, None).await?;
    let said = |text: &str| {
        let bodies = page.events.iter().filter_map(|e| e["body"].as_str());
        bodies.filter(|body| body.contains(text)).count()
    };
    assert_eq!(said(&format!("Queued worker {id} dropped.")), 1, "{page:?}");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn appointed_review_blocks_old_clients_and_requires_a_fresh_list_for_changed_chairs() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let shared = front.primary();
    let set = |name: &'static str| async move {
        shared
            .on_set_chair(
                &SessionSelector::default(),
                Some(project()),
                agent(name),
                None,
            )
            .await
            .unwrap()
    };
    set("lead").await;
    let off = shared.roles_now();
    let before = serde_json::to_value(&off).unwrap();
    assert!(before["chairs"][0].get("appointed_authority").is_none());
    let request = Request::Personal(ipc::PersonalRequest::EnableChairs {
        reviewed: front.chair_review().await.unwrap(),
    });
    let legacy = front.local_reader(Reads::Basic);
    assert!(
        !front
            .confirmed_chair_action(true, &request)
            .await
            .unwrap()
            .ok
    );
    assert!(!front.requires_appointed_reader());
    drop(legacy);
    set("next").await;
    let reply = front.confirmed_chair_action(true, &request).await.unwrap();
    assert!(!reply.ok);
    assert!(reply.error.unwrap().message.contains("Chair list changed"));
    assert!(!front.requires_appointed_reader());
    let info = shared.verified_chair_info(&project()).await.unwrap();
    assert_eq!(info.chair, Some(agent("next")));
    assert!(info.appointment().is_none());
    assert!(
        !front
            .confirmed_chair_action(true, &request)
            .await
            .unwrap()
            .ok
    );
    enable(&front).await;
    assert_eq!(
        shared
            .verified_chair_info(&project())
            .await
            .unwrap()
            .appointment()
            .unwrap()
            .chair,
        agent("next")
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn appointed_pending_checks_observe_replacement_return_and_removal() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let shared = front.primary();
    enable(&front).await;
    let c = project();
    for change in ["replacement", "return", "removal"] {
        let term = appoint(shared, "lead").await;
        shared
            .store
            .record_worker(change, &c, &agent("worker"), &term)
            .unwrap();
        assert!(
            shared
                .store
                .worker_term(change, &c, &agent("next"))
                .is_err()
        );
        let saved = shared
            .store
            .worker_term(change, &c, &agent("worker"))
            .unwrap();
        let lock = shared.chair_change(&c).await;
        let reopened = crate::state::Store::open(&Paths::new(dir.path()).state_db()).unwrap();
        let restored = reopened.worker_term(change, &c, &agent("worker")).unwrap();
        assert_eq!(restored.as_ref(), Some(&term));
        // Only launches requested by a chair wait for the chair lock.
        let mut dispatch = Box::pin(shared.check_appointment(&c, Some(&term)));
        assert!(futures::poll!(&mut dispatch).is_pending());
        assert_eq!(saved, restored);
        assert!(shared.check_appointment(&c, None).await.unwrap().is_none());
        if change == "removal" {
            shared
                .api
                .set_committee_seat(
                    &c,
                    &senate_core::api::SetCommitteeSeat {
                        senator: agent("lead"),
                        action: senate_core::CommitteeSeatAction::Unseat,
                        id: EventId::new(),
                        acted_by: None,
                        duty: None,
                        keep_alias: false,
                    },
                )
                .await
                .unwrap();
        } else {
            shared
                .appoint_current(&c, &agent("next"), ChairDecision::Person { verified: true })
                .await
                .unwrap();
            if change == "return" {
                shared
                    .appoint_current(&c, &agent("lead"), ChairDecision::Person { verified: true })
                    .await
                    .unwrap();
            }
        }
        drop(lock);
        assert!(dispatch.await.is_err());
        // A person or a message with its own permit does not inherit
        // the worker's historical term after a restart.
        assert!(shared.check_appointment(&c, None).await.unwrap().is_none());
        let now = shared.verified_chair_info(&c).await.unwrap();
        if let Some(active) = now.appointment() {
            assert_ne!(active.id, term);
            assert!(
                shared
                    .check_appointment(&c, Some(&active.id))
                    .await
                    .unwrap()
                    .is_some()
            );
        } else {
            assert_eq!(change, "removal");
        }
    }
    server.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn appointed_prompt_is_bound_to_the_launch_and_exact_wait() -> anyhow::Result<()> {
    exercise_prompt(false, false, false).await
}

#[cfg(unix)]
#[tokio::test]
async fn appointed_prompt_successor() -> anyhow::Result<()> {
    exercise_prompt(false, false, true).await
}

#[cfg(unix)]
#[tokio::test]
async fn appointed_prompt_worker_on_node() -> anyhow::Result<()> {
    exercise_prompt(false, true, false).await
}

#[cfg(unix)]
#[tokio::test]
async fn appointed_prompt_chair_on_node() -> anyhow::Result<()> {
    exercise_prompt(true, false, false).await
}

#[cfg(unix)]
pub(super) async fn paired(
    server: &senate_server::Running,
    front: Arc<Front>,
    dir: &std::path::Path,
) -> anyhow::Result<(Arc<Front>, watch::Sender<bool>)> {
    use crate::remote::{Client, Scopes, Service, node::NodeConnector};
    let (service, listener) = Service::for_test(&dir.join("tls")).await?;
    let (_, credentials) = service.grant_for_test(
        "laptop",
        Scopes {
            node: true,
            ..Default::default()
        },
    )?;
    let client = Client::from_credentials(&credentials)?;
    let link = Arc::new(super::node_mode::HubLink::new(
        "studio".into(),
        client.clone(),
    ));
    let routes = server.local_bridge.clone().unwrap();
    // As the control plane passes a node's requests on ([`Front::node_api`]).
    let local: crate::client::LocalTransport = Arc::new(move |request, _| {
        let routes = routes.clone();
        Box::pin(async move { routes.send(request, None).await })
    });
    let mut laptop = test_front_configured(&dir.join("node"), "laptop", Some(local), |_, cfg| {
        cfg.token.clear()
    })
    .await;
    laptop.hub = Some(link.clone());
    let laptop = Arc::new(laptop);
    let (stop, shutdown) = watch::channel(false);
    tokio::spawn(service.serve(listener, front, shutdown.clone()));
    let handler = Arc::new(super::node_mode::FrontNode::new(
        laptop.clone(),
        "studio".into(),
    ));
    let connector = NodeConnector::new(client, handler).with_status(link.connected.clone());
    tokio::spawn(connector.run(shutdown));
    tokio::time::timeout(Duration::from_secs(6), async {
        while !link.online() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    laptop.primary().verified_me().await?;
    Ok((laptop, stop))
}

#[cfg(unix)]
async fn exercise_prompt(
    chair_remote: bool,
    worker_remote: bool,
    successor: bool,
) -> anyhow::Result<()> {
    use crate::approvals::{AcpRequest, Decision};
    use crate::delivery::acp::{Receipt, SocketRequest, write_json};
    use crate::state::{HostedRegistration, SessionUpsert};
    let dir = crate::testenv::short_tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let shared = front.primary();
    enable(&front).await;
    let term = appoint(shared, "lead").await;
    let chair = if successor {
        appoint(shared, "next").await;
        "next"
    } else {
        "lead"
    };
    let front = Arc::new(front);
    let pair = if chair_remote || worker_remote {
        Some(paired(&server, front.clone(), dir.path()).await?)
    } else {
        None
    };
    let source = if chair_remote {
        &pair.as_ref().unwrap().0
    } else {
        &front
    };
    let target = if worker_remote {
        &pair.as_ref().unwrap().0
    } else {
        &front
    };
    let shared = target.primary();
    let c = project();
    let socket = dir.path().join("prompt.sock");
    let listener = tokio::net::UnixListener::bind(&socket)?;
    let upsert = |id: &str, name: &str, runtime| SessionUpsert {
        session_id: id.into(),
        cwd: dir.path().into(),
        git_root: None,
        branch: None,
        inferred_committee: None,
        socket: None,
        token: None,
        claude_pid: None,
        transcript_path: None,
        ancestor_pids: vec![],
        runtime,
        agent: agent(name),
        agent_source: crate::agent::AgentSource::Session,
    };
    source
        .primary()
        .store
        .upsert_session(&upsert("lead", chair, Runtime::Claude))?;
    source.primary().store.join_session("lead", &c)?;
    let selector = SessionSelector {
        session_id: Some("lead".into()),
        claude_pid: None,
    };
    let mut owners = Vec::new();
    let notice = shared
        .api
        .append(
            &NewEvent::new(
                c.clone(),
                Kind::Question,
                Address::senator(&agent("worker")),
                "permission",
            )
            .to(Address::Chair)
            .with_meta(meta::HOSTED_APPROVAL, serde_json::json!(true)),
        )
        .await?
        .event
        .seq;
    for (seq, name, appointment) in [
        (1, chair, Some(&term)),
        (2, "worker", None),
        (4, "foreign", Some(&term)),
        (3, "worker", Some(&term)),
    ] {
        let id = EventId::new();
        let path = crate::host::directory(&Paths::new(&shared.home), &id);
        std::fs::create_dir_all(&path)?;
        let owner = std::fs::File::create_new(path.join("owner"))?;
        owner.lock()?;
        owners.push(owner);
        let sid = format!("acp:{seq}");
        let worker = shared.store.register_hosted_launch(
            &upsert(&sid, name, Runtime::Acp),
            &id,
            &c,
            HostedRegistration {
                cursor: None,
                model: &Default::default(),
                review_mode: None,
                private_codex: false,
                project: Default::default(),
            },
            appointment,
        )?;
        shared
            .relay
            .acp_opened(
                &sid,
                seq,
                1,
                socket.clone(),
                AcpRequest {
                    kind: agentamer::acp::ToolKind::Edit,
                    decisions: vec![Decision::Allow, Decision::Deny],
                    current: Box::new(|| true),
                },
            )
            .unwrap();
        shared.store.edit_hosted_approvals(&id, |state| {
            assert!(super::hosted_approvals::open_notice(
                state,
                &worker,
                123,
                format!("{sid}:acp-1-{seq}"),
                Some("Edit".into()),
                None,
            ));
            state.notices[0].seq = Some(if seq == 3 { notice } else { Seq(seq + 100) });
            true
        })?;
        if seq != 3 {
            let proof = source.primary().chair_relay(&selector).await?;
            assert!(
                shared
                    .answer_chair_prompt(&proof, Seq(seq + 100), true)
                    .await
                    .is_err()
            );
        }
    }
    if worker_remote {
        shared.publish(WatchEvent::Sessions);
        tokio::time::timeout(Duration::from_secs(5), async {
            while front
                .machines
                .find_senator_node(&AliasName {
                    committee: Some(c.clone()),
                    alias: agent("worker"),
                })
                .is_none()
            {
                tokio::task::yield_now().await;
            }
        })
        .await?;
    }
    let receive = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = tokio::io::BufReader::new(stream);
        let line = ipc::read_line(&mut stream).await.unwrap().unwrap();
        let SocketRequest::Answer { answer } = serde_json::from_str(&line).unwrap() else {
            panic!()
        };
        assert_eq!(
            answer.actor,
            Some(Address::senator(&agent(chair)).in_text())
        );
        assert_eq!(answer.permission, 3);
        assert_eq!(answer.decision, Decision::Allow);
        write_json(stream.get_mut(), &Receipt::Answered(answer.decision))
            .await
            .unwrap();
    };
    let respond = async {
        let reply = Box::pin(source.dispatch_authorized(Request::ChairPrompt {
            relay: None,
            session: selector.clone(),
            seq: notice,
            allow: true,
        }))
        .await;
        assert!(reply.ok, "{:?}", reply.error);
        assert!(
            !serde_json::from_value::<ipc::ApproveSessionReply>(reply.result.unwrap())
                .unwrap()
                .audit_pending
        );
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(respond, receive);
    })
    .await?;
    assert!(!source.route_chair_prompt(selector, notice, false).await.ok);
    server.shutdown().await?;
    Ok(())
}

/// A Claude Code session `id` of `name`, as this machine records it.
#[cfg(unix)]
fn claude_session(cwd: &std::path::Path, id: &str, name: &str) -> crate::state::SessionUpsert {
    crate::state::SessionUpsert {
        session_id: id.into(),
        cwd: cwd.into(),
        git_root: None,
        branch: None,
        inferred_committee: None,
        socket: None,
        token: None,
        claude_pid: None,
        transcript_path: None,
        ancestor_pids: vec![],
        runtime: Runtime::Claude,
        agent: agent(name),
        agent_source: crate::agent::AgentSource::Session,
    }
}

/// The session "work" of the worker in a terminal that Senate runs, started by the
/// chair with `term` if one is given. It runs while the file stays open.
#[cfg(unix)]
pub(super) fn hosted_worker(
    shared: &Shared,
    term: Option<&EventId>,
) -> anyhow::Result<(EventId, std::fs::File)> {
    let paths = Paths::new(&shared.home);
    let id = EventId::new();
    let host = crate::host::directory(&paths, &id);
    std::fs::create_dir_all(&host)?;
    let owner = std::fs::File::create_new(host.join("owner"))?;
    owner.lock()?;
    shared.store.register_hosted_launch(
        &claude_session(&shared.home, "work", "worker"),
        &id,
        &project(),
        crate::state::HostedRegistration {
            cursor: None,
            model: &Default::default(),
            review_mode: None,
            private_codex: false,
            project: Default::default(),
        },
        term,
    )?;
    Ok((id, owner))
}

/// Claude Code reports a request first and its notification later. The chair
/// answers the request the notice was opened for, and no other.
#[cfg(unix)]
#[tokio::test]
async fn chair_answers_the_claude_request_its_notice_was_opened_for() -> anyhow::Result<()> {
    use crate::host_approval::{ClaudeApprovalSignal, observed_at};
    use tokio::io::AsyncWriteExt as _;
    let dir = crate::testenv::short_tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let front = Arc::new(front);
    let shared = front.primary();
    enable(&front).await;
    let term = appoint(shared, "lead").await;
    let c = project();
    let chair = claude_session(dir.path(), "lead", "lead");
    shared.store.upsert_session(&chair)?;
    shared.store.join_session("lead", &c)?;
    let selector = SessionSelector {
        session_id: Some("lead".into()),
        claude_pid: None,
    };
    let (id, _owner) = hosted_worker(shared, Some(&term))?;
    let paths = Paths::new(&shared.home);
    let terminal = tokio::net::UnixListener::bind(crate::host::control::socket(&paths, &id))?;
    let request = |fingerprint: &str| ClaudeApprovalSignal::Requested {
        tool: "Bash".into(),
        fingerprint: fingerprint.into(),
        confirmation_label: None,
    };
    let signal = async |signal| {
        shared
            .on_hosted_claude_approval("work", &id, observed_at(), signal)
            .await
            .unwrap();
    };
    let post = async || {
        let seq = shared
            .api
            .append(
                &NewEvent::new(
                    c.clone(),
                    Kind::Question,
                    Address::senator(&agent("worker")),
                    "permission",
                )
                .to(Address::Chair)
                .with_meta(meta::HOSTED_APPROVAL, serde_json::json!(true)),
            )
            .await
            .unwrap()
            .event
            .seq;
        shared
            .store
            .edit_hosted_approvals(&id, |state| {
                state.notices.last_mut().unwrap().seq = Some(seq);
                true
            })
            .unwrap();
        seq
    };
    let answer = async |seq, allow| {
        Box::pin(front.dispatch_authorized(Request::ChairPrompt {
            relay: None,
            session: selector.clone(),
            seq,
            allow,
        }))
        .await
    };

    signal(request("first")).await;
    signal(ClaudeApprovalSignal::Pending).await;
    let first = post().await;
    let typed = async {
        let (stream, _) = terminal.accept().await.unwrap();
        let mut stream = tokio::io::BufReader::new(stream);
        let line = ipc::read_line(&mut stream).await.unwrap().unwrap();
        stream
            .get_mut()
            .write_u8(crate::host::control::ANSWERED)
            .await
            .unwrap();
        line
    };
    let (reply, line) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(answer(first, false), typed)
    })
    .await?;
    assert!(reply.ok, "{:?}", reply.error);
    assert!(line.contains("deny"), "{line}");

    let refused = async |seq, why: &str| {
        let reply = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                biased;
                _ = terminal.accept() => panic!("typed into the terminal: {why}"),
                reply = answer(seq, true) => reply,
            }
        })
        .await
        .unwrap();
        assert!(!reply.ok, "{why}");
    };
    let end = async || shared.on_claude_turn_end("work").await.unwrap();

    // The same command again, before its own notification.
    signal(request("again")).await;
    signal(ClaudeApprovalSignal::Pending).await;
    let seq = post().await;
    signal(request("again")).await;
    refused(seq, "a newer request is open").await;
    signal(ClaudeApprovalSignal::Pending).await;
    refused(seq, "its notification names neither").await;
    end().await;

    // Two requests before the first notification. The notice names the later
    // one, the terminal shows the earlier one.
    signal(request("earlier")).await;
    signal(request("later")).await;
    signal(ClaudeApprovalSignal::Pending).await;
    let seq = post().await;
    refused(seq, "the notice may name the wrong one").await;
    end().await;

    // Two overlap and the later one finishes first: the earlier one is still
    // open, whatever is asked next.
    signal(request("slow")).await;
    signal(request("quick")).await;
    signal(ClaudeApprovalSignal::Finished {
        fingerprint: "quick".into(),
        failed: false,
        interrupted: false,
    })
    .await;
    signal(request("next")).await;
    signal(ClaudeApprovalSignal::Pending).await;
    let seq = post().await;
    refused(seq, "an earlier request never finished").await;
    // Its notice was written while two were open: finishing the other one
    // does not make it certain.
    signal(ClaudeApprovalSignal::Finished {
        fingerprint: "slow".into(),
        failed: false,
        interrupted: false,
    })
    .await;
    refused(seq, "the notice was written while two were open").await;
    end().await;

    // The terminal has the last word: someone typed since the check.
    let state = || {
        let states = shared.store.hosted_approval_states().unwrap();
        states.into_iter().find(|(host, _)| host == &id).unwrap().1
    };
    assert!(state().claude_open.is_empty());
    signal(request("typed")).await;
    signal(ClaudeApprovalSignal::Pending).await;
    let seq = post().await;
    let stale = async {
        let (stream, _) = terminal.accept().await.unwrap();
        let mut stream = tokio::io::BufReader::new(stream);
        let line = ipc::read_line(&mut stream).await.unwrap().unwrap();
        let stream = stream.get_mut();
        stream.write_u8(crate::host::control::STALE).await.unwrap();
        line
    };
    let (reply, line) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(answer(seq, true), stale)
    })
    .await?;
    assert!(!reply.ok);
    assert!(line.contains("checked"), "{line}");
    assert!(state().claude.is_some(), "still open for the person");
    end().await;

    // One saved before Senate kept all that are open.
    signal(request("saved")).await;
    shared.store.edit_hosted_approvals(&id, |state| {
        state.claude_open.clear();
        true
    })?;
    signal(request("fresh")).await;
    signal(ClaudeApprovalSignal::Pending).await;
    let seq = post().await;
    refused(seq, "the saved request may still be shown").await;
    end().await;

    // An older request whose hook arrives late.
    let older = observed_at();
    signal(request("shown")).await;
    signal(ClaudeApprovalSignal::Pending).await;
    let seq = post().await;
    shared
        .on_hosted_claude_approval("work", &id, older, request("late"))
        .await
        .unwrap();
    refused(seq, "an older request is open as well").await;
    end().await;

    // A single request can be answered again afterwards.
    signal(request("last")).await;
    signal(ClaudeApprovalSignal::Pending).await;
    let seq = post().await;
    let typed = async {
        let (stream, _) = terminal.accept().await.unwrap();
        let mut stream = tokio::io::BufReader::new(stream);
        ipc::read_line(&mut stream).await.unwrap().unwrap();
        stream
            .get_mut()
            .write_u8(crate::host::control::ANSWERED)
            .await
            .unwrap();
    };
    let (reply, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(answer(seq, true), typed)
    })
    .await?;
    assert!(reply.ok, "{:?}", reply.error);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn appointed_ordinary_authorization_uses_only_the_existing_reads() {
    let dir = tempfile::tempdir().unwrap();
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (server, front) = rig_counted(
        dir.path(),
        Arc::new(senate_log::MemoryStore::new()),
        reads.clone(),
        "alice",
        false,
    )
    .await;
    let shared = front.primary();
    let selector = SessionSelector::default();
    let caller = ipc::RemoteSpawnCaller::Session {
        senator: agent("lead"),
        committee: Some(project()),
        managed_acp: false,
    };
    for enabled in [false, true] {
        if enabled {
            enable(&front).await;
            appoint(shared, "lead").await;
        }
        reads.store(0, Ordering::SeqCst);
        let human = shared.authorize_spawn(&selector, None).await.unwrap();
        assert!(
            shared
                .check_appointment(&project(), human.appointment.as_ref())
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(reads.swap(0, Ordering::SeqCst), 1);
        let auth = shared
            .authorize_spawn(&selector, Some(&caller))
            .await
            .unwrap();
        assert_eq!(auth.appointment.is_some(), enabled);
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn appointed_speaker_agent_only_decides_in_its_own_session() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, front) = rig_counted(
        dir.path(),
        Arc::new(senate_log::MemoryStore::new()),
        Arc::default(),
        "next",
        false,
    )
    .await;
    server
        .admin()
        .unwrap()
        .set_appointed_authority(true)
        .await?;
    let shared = front.primary();
    shared.verified_me().await?;
    for name in ["worker", "next"] {
        shared.store.upsert_session(&crate::state::SessionUpsert {
            session_id: name.into(),
            cwd: dir.path().into(),
            git_root: None,
            branch: None,
            inferred_committee: None,
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            ancestor_pids: vec![],
            runtime: Runtime::Claude,
            agent: agent(name),
            agent_source: crate::agent::AgentSource::Session,
        })?;
        shared.store.join_session(name, &project())?;
        let selector = SessionSelector {
            session_id: Some(name.into()),
            claude_pid: None,
        };
        let result = shared
            .on_set_chair(
                &selector,
                Some(project()),
                agent("lead"),
                Some(&agent("next")),
            )
            .await;
        if name == "worker" {
            assert!(result.is_err());
            assert!(front.presiding(&selector).await.is_err());
        } else {
            assert_eq!(front.presiding(&selector).await?.1, agent("next"));
            let info = result?;
            let term = info.appointment().unwrap();
            assert_eq!(term.by, agent("next"));
            assert!(matches!(
                term.basis,
                senate_core::AppointmentBasis::Speaker {
                    session: true,
                    unverified: false,
                    ..
                }
            ));
        }
    }
    server.shutdown().await?;
    Ok(())
}

/// The person whose agent is Speaker switches the rule on. That appoints
/// nobody: the chairs are for the agent to appoint, in its own session.
#[tokio::test]
async fn the_person_behind_an_agent_speaker_enables_chairs() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, front) =
        rig_counted(dir.path(), Arc::default(), Arc::default(), "next", false).await;
    let shared = front.primary();
    let admin = server.admin().unwrap();
    admin.set_chair(&project(), agent("lead")).await?;
    let shown = async || -> anyhow::Result<String> {
        let review = front.chair_review().await?;
        Ok(review.chair_line(&review.chairs[0], Locale::En))
    };
    assert_eq!(shown().await?, "lead · coordinates only");
    #[cfg(target_os = "macos")]
    {
        let reviewed = front.chair_review().await?;
        let request = Request::Personal(ipc::PersonalRequest::EnableChairs { reviewed });
        let sheet = crate::app_confirmation::request_reason(&request, "senate", Locale::En);
        assert!(sheet.contains("next, the Speaker, appoints"), "{sheet}");
    }
    enable(&front).await;
    assert!(front.requires_appointed_reader());
    assert!(front.chair_review().await?.enabled);
    assert_eq!(shown().await?, "lead · coordinates only");
    let info = shared.verified_chair_info(&project()).await?;
    assert_eq!(info.chair, Some(agent("lead")));
    assert!(info.appointments.is_empty());

    let person = ChairDecision::Person { verified: true };
    let refused = shared
        .appoint_current(&project(), &agent("lead"), person)
        .await;
    assert!(refused.is_err());
    let speaker = ChairDecision::Session(agent("next"));
    let info = shared
        .appoint_current(&project(), &agent("lead"), speaker)
        .await?;
    assert_eq!(info.appointment().unwrap().by, agent("next"));
    assert_eq!(shown().await?, "lead · appointed");
    server.shutdown().await?;
    Ok(())
}

/// What the person confirmed names no chair to appoint while an agent is
/// Speaker, so it does not count once the person is Speaker, and the other way
/// round.
#[tokio::test]
async fn a_list_reviewed_under_another_speaker_is_not_confirmed() -> anyhow::Result<()> {
    for (before, now) in [("next", "alice"), ("alice", "next")] {
        let dir = tempfile::tempdir()?;
        let store = Arc::new(senate_log::MemoryStore::new());
        let under = |speaker| {
            let store = store.clone();
            rig_counted(dir.path(), store, Arc::default(), speaker, false)
        };
        let (server, front) = under(before).await;
        let admin = server.admin().unwrap();
        admin.set_chair(&project(), agent("lead")).await?;
        let reviewed = front.chair_review().await?;
        drop(front);
        server.shutdown().await?;
        let (server, front) = under(now).await;
        let request = Request::Personal(ipc::PersonalRequest::EnableChairs { reviewed });
        let reply = front.confirmed_chair_action(true, &request).await.unwrap();
        let refused = reply.error.expect("the list is out of date").message;
        assert!(refused.contains("Speaker changed"), "{refused}");
        assert!(!front.requires_appointed_reader());
        assert!(!front.chair_review().await?.enabled);
        server.shutdown().await?;
    }
    Ok(())
}

/// Somebody else's agent is Speaker: their person decides, not this one.
#[tokio::test]
async fn only_whoever_runs_the_speaker_enables_chairs() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, front) =
        rig_counted(dir.path(), Arc::default(), Arc::default(), "foreign", true).await;
    assert!(front.chair_review().await.is_err());
    let desk = front.primary().personal.clone().unwrap();
    assert!(desk.enable_appointed_authority().await.is_err());
    let me = front.primary().verified_me().await?;
    assert!(!me.appointed_authority);
    server.shutdown().await?;
    Ok(())
}

/// The person who runs the Speaker switches the command chain on and off. No
/// event tells of it, so the machine they do it on has to know at once.
#[tokio::test]
async fn the_person_switches_the_command_chain() -> anyhow::Result<()> {
    use ipc::PersonalRequest as P;

    for speaker in ["alice", "next"] {
        let dir = tempfile::tempdir()?;
        let (server, front) =
            rig_counted(dir.path(), Arc::default(), Arc::default(), speaker, false).await;
        let shared = front.primary();
        let on = |speaker: &str| P::EnableChain {
            speaker: format!("senator::{speaker}").parse().unwrap(),
        };
        let switch = async |request| {
            let request = Request::Personal(request);
            let reply = front.confirmed_chair_action(true, &request).await.unwrap();
            reply.error.map(|error| error.message)
        };
        let refused = switch(on(speaker)).await.unwrap();
        assert!(refused.contains("desk chairs --enable first"), "{refused}");
        enable(&front).await;
        let refused = switch(on("worker")).await.unwrap();
        assert!(refused.contains("Speaker changed"), "{refused}");
        let older = front.local_reader(Reads::Appointed);
        let refused = switch(on(speaker)).await.unwrap();
        let why = format!("The command chain stays off: {}", ipc::OLD_CHAIN_READER);
        assert!(refused.contains(&why), "{refused}");
        assert_eq!(front.refuses(Reads::Appointed), None);
        assert!(!front.chair_review().await?.chain);
        drop(older);

        #[cfg(target_os = "macos")]
        {
            let request = Request::Personal(on(speaker));
            let sheet = crate::app_confirmation::request_reason(&request, "senate", Locale::En);
            let asked = format!("chairs ask {speaker}, the Speaker");
            assert!(sheet.contains(&asked), "{sheet}");
        }
        for _ in 0..2 {
            assert_eq!(switch(on(speaker)).await, None);
            assert!(shared.command_chain());
            assert!(front.chair_review().await?.chain);
        }
        for _ in 0..2 {
            assert_eq!(switch(P::DisableChain).await, None);
            assert!(!shared.command_chain());
            assert!(!front.chair_review().await?.chain);
        }
        // What was written while it was on stays in the log.
        assert!(front.refuses(Reads::Appointed).is_some());
        assert_eq!(shared.store.reader_state()?, (Reads::Chain, false));
        server.shutdown().await?;
    }
    Ok(())
}

/// A compute node hears of the switch at once. Until it does, it serves
/// clients that cannot read the chain.
#[cfg(unix)]
#[tokio::test]
async fn a_compute_node_hears_that_the_command_chain_was_switched() -> anyhow::Result<()> {
    use ipc::PersonalRequest as P;

    let dir = crate::testenv::short_tempdir()?;
    let (server, front) = rig(dir.path(), Arc::default()).await;
    enable(&front).await;
    let hub = Arc::new(front);
    let (node, _stop) = paired(&server, hub.clone(), dir.path()).await?;
    assert_eq!(node.refuses(Reads::Appointed), None);
    let speaker = "senator::alice".parse()?;
    for (is_on, request) in [(true, P::EnableChain { speaker }), (false, P::DisableChain)] {
        let request = Request::Personal(request);
        let reply = hub.confirmed_chair_action(true, &request).await.unwrap();
        assert!(reply.ok, "{:?}", reply.error);
        tokio::time::timeout(Duration::from_secs(6), async {
            while node.primary().command_chain() != is_on {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert!(node.refuses(Reads::Appointed).is_some());
    }
    server.shutdown().await?;
    Ok(())
}

/// The answer to the switch may get lost, and what `/v1/me` says after it.
/// Older clients stay out all the same, whether the machine hears of the chain
/// later or the person switches it off first.
#[tokio::test]
async fn a_chain_whose_switch_was_not_answered_is_remembered() -> anyhow::Result<()> {
    for heard in [true, false] {
        let dir = tempfile::tempdir()?;
        let (server, front) = rig(dir.path(), Arc::default()).await;
        let shared = front.primary();
        enable(&front).await;
        // What the switch leaves behind when nothing answers it.
        let gate = &shared.machines.require_chain;
        gate.store(true, Ordering::SeqCst);
        server.admin().unwrap().set_command_chain(true).await?;
        assert_eq!(shared.store.reader_state()?.0, Reads::Appointed);
        if heard {
            shared.verified_me().await?;
        } else {
            let off = Request::Personal(ipc::PersonalRequest::DisableChain);
            let reply = front.confirmed_chair_action(true, &off).await.unwrap();
            assert!(reply.ok, "{:?}", reply.error);
            assert!(!shared.command_chain());
        }
        assert_eq!(shared.store.reader_state()?.0, Reads::Chain);
        assert!(front.refuses(Reads::Appointed).is_some());
        server.shutdown().await?;
    }
    Ok(())
}

/// Nobody switches it without the person's confirmation, or where somebody else
/// leads.
#[tokio::test]
async fn only_whoever_runs_the_speaker_switches_the_command_chain() -> anyhow::Result<()> {
    use ipc::PersonalRequest as P;

    let dir = tempfile::tempdir()?;
    let (server, front) =
        rig_counted(dir.path(), Arc::default(), Arc::default(), "foreign", true).await;
    let front = Arc::new(front);
    let shared = front.primary();
    let admin = server.admin().unwrap();
    admin.set_appointed_authority(true).await?;
    let speaker = "senator::foreign".parse()?;
    for (is_on, request) in [(false, P::EnableChain { speaker }), (true, P::DisableChain)] {
        admin.set_command_chain(is_on).await?;
        let desk = shared.personal.clone().unwrap();
        assert!(desk.set_command_chain(!is_on).await.is_err());
        let request = Request::Personal(request);
        assert!(crate::app_confirmation::required(&request));
        assert!(approval_guard::always_requires_touch(&request));
        let unconfirmed = front
            .guarded_dispatch(Some(std::process::id()), "", request.clone())
            .await;
        assert!(unconfirmed.error.unwrap().message.contains("in person"));
        let reply = front.confirmed_chair_action(true, &request).await.unwrap();
        assert!(!reply.ok, "{request:?}");
        assert_eq!(shared.verified_me().await?.command_chain, is_on);
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn appointed_rollout_reopens_the_confirmed_row_after_restart() -> anyhow::Result<()> {
    for verified in [false, true] {
        resume_after_restart(verified).await?;
    }
    Ok(())
}
async fn resume_after_restart(verified: bool) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Arc::new(senate_log::MemoryStore::new());
    let (server, front) = rig(dir.path(), store.clone()).await;
    let shared = front.primary();
    shared
        .on_set_chair(
            &SessionSelector::default(),
            Some(project()),
            agent("lead"),
            None,
        )
        .await?;
    let mut change = appointment_request(shared, "lead").await;
    change.unverified = !verified;
    let me = shared.verified_me().await?;
    let scope = format!("{}:{}:{}", me.senate, me.person, me.epoch);
    shared
        .store
        .save_chair_rollout(&scope, std::slice::from_ref(&change))?;
    server
        .admin()
        .unwrap()
        .set_appointed_authority(true)
        .await?;
    drop(front);
    server.shutdown().await?;
    let (server, front) = rig(dir.path(), store).await;
    let shared = front.primary();
    assert!(super::verify_person(shared).await?);
    let (_tx, rx) = tokio::sync::watch::channel(false);
    super::reconcile_chairs(shared.clone(), rx).await;
    check_presence(shared, &project(), verified).await?;
    let info = shared.verified_chair_info(&project()).await?;
    assert_eq!(info.appointment().unwrap().id, change.id);
    assert!(shared.store.chair_rollout(&scope)?.is_none());
    super::verify_person(shared).await?;
    assert_eq!(
        shared
            .verified_chair_info(&project())
            .await?
            .appointments
            .len(),
        1
    );
    server.shutdown().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn appointed_local_client_negotiates_before_a_read() -> anyhow::Result<()> {
    use tokio::io::{AsyncWriteExt, BufReader};
    let dir = tempfile::tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let front = Arc::new(front);
    let (tx, rx) = watch::channel(false);
    let (client, daemon) = crate::local::Stream::pair()?;
    let run = tokio::spawn(super::dispatch::serve_connection(front.clone(), daemon, rx));
    let mut io = BufReader::new(client);
    let legacy = b"{\"op\":\"ping\"}\n";
    io.get_mut().write_all(legacy).await?;
    let read = async |io: &mut BufReader<crate::local::Stream>| -> Reply {
        serde_json::from_str(&ipc::read_line(io).await.unwrap().unwrap()).unwrap()
    };
    assert!(read(&mut io).await.ok);
    enable(&front).await;
    io.get_mut().write_all(legacy).await?;
    assert_eq!(
        read(&mut io).await.error.unwrap().message,
        ipc::OLD_CHAIR_READER
    );
    let modern = ipc::request_line(&dir.path().join("fixture"), &Request::Ping).await?;
    io.get_mut().write_all(&modern).await?;
    assert!(read(&mut io).await.ok);
    let mut client = ipc::IpcClient::from_stream(&dir.path().join("fixture"), io.into_inner());
    let _: serde_json::Value = client.call(&Request::Ping, Duration::from_secs(3)).await?;
    let _: serde_json::Value = client.call(&Request::Ping, Duration::from_secs(3)).await?;
    drop(client);

    // 0.48.4 reads the work of appointed chairs, not the command chain. What
    // the chain wrote stays in the log when it is off again.
    let (client, daemon) = crate::local::Stream::pair()?;
    let rx = tx.subscribe();
    let again = tokio::spawn(super::dispatch::serve_connection(front.clone(), daemon, rx));
    let mut io = BufReader::new(client);
    let older = b"{\"op\":\"ping\",\"reads_appointed_requests\":true}\n";
    io.get_mut().write_all(older).await?;
    assert!(read(&mut io).await.ok);
    let admin = server.admin().unwrap();
    for on in [true, false] {
        admin.set_command_chain(on).await?;
        front.primary().verified_me().await?;
        assert_eq!(front.primary().command_chain(), on);
        io.get_mut().write_all(older).await?;
        assert_eq!(
            read(&mut io).await.error.unwrap().message,
            ipc::OLD_CHAIN_READER
        );
        io.get_mut().write_all(&modern).await?;
        assert!(read(&mut io).await.ok);
    }
    drop(io);
    again.await?;
    // Known again after a restart, before the server says anything.
    assert_eq!(front.primary().store.reader_state()?, (Reads::Chain, false));
    drop(tx);
    run.await?;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn appointed_review_includes_only_active_joint_agreements() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let shared = front.primary();
    let other: CommitteeId = "second".parse()?;
    shared
        .api
        .heartbeat(
            &other,
            &senate_core::api::Heartbeat {
                agent: agent("next"),
                dir: None,
                branch: None,
                hosted: None,
                paused: false,
                sessions: 1,
                cursor: Seq::ZERO,
                left: false,
            },
        )
        .await?;
    let mandate = senate_core::joint::JointMandate {
        name: "together".parse()?,
        committees: vec![project(), other],
        participants: Default::default(),
        scope: Default::default(),
        ttl_secs: Some(3600),
        goal: Some("coordinate".into()),
    };
    shared.api.open_joint(&mandate).await?;
    let reviewed = front.chair_review().await?;
    assert_eq!(reviewed.joints.len(), 1);
    assert_eq!(reviewed.joints[0].joint.mandate, mandate);
    shared.api.dissolve_joint(&mandate.name, None).await?;
    assert!(front.chair_review().await?.joints.is_empty());
    assert!(
        !front
            .confirmed_chair_action(
                true,
                &Request::Personal(ipc::PersonalRequest::EnableChairs { reviewed })
            )
            .await
            .unwrap()
            .ok
    );
    assert!(!front.requires_appointed_reader());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn appointed_other_persons_worker_cannot_receive_a_task() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, front) = rig_counted(
        dir.path(),
        Arc::new(senate_log::MemoryStore::new()),
        Arc::default(),
        "alice",
        true,
    )
    .await;
    let shared = front.primary();
    let reviewed = front.chair_review().await?;
    assert!(
        !front
            .confirmed_chair_action(
                true,
                &Request::Personal(ipc::PersonalRequest::EnableChairs { reviewed })
            )
            .await
            .unwrap()
            .ok
    );
    // Simulate a second principal being added after activation.
    server
        .admin()
        .unwrap()
        .set_appointed_authority(true)
        .await?;
    assert!(
        !shared
            .verified_me()
            .await?
            .agents
            .contains(&agent("foreign"))
    );
    appoint(shared, "lead").await;
    let request = NewEvent::new(
        project(),
        Kind::Request,
        Address::senator(&agent("lead")),
        "compile",
    )
    .to(Address::senator(&agent("foreign")));
    assert!(shared.post_message(request, None).await.is_err());
    server.shutdown().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn appointed_person_on_node() -> anyhow::Result<()> {
    for verified in [false, true] {
        node_person(verified).await?;
    }
    Ok(())
}
#[cfg(unix)]
async fn node_person(verified: bool) -> anyhow::Result<()> {
    let dir = crate::testenv::short_tempdir()?;
    let (server, mut front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    enable(&front).await;
    front.user_presence_auth = verified;
    let front = Arc::new(front);
    let (laptop, _stop) = paired(&server, front.clone(), dir.path()).await?;
    let req = Request::SetChair {
        session: SessionSelector::default(),
        committee: Some(project()),
        senator: agent("lead"),
    };
    assert!(
        front
            .node_up_call("laptop", req.clone(), true, true)
            .await
            .is_err()
    );
    if verified {
        assert!(
            front
                .node_up_call("laptop", req.clone(), false, false)
                .await
                .is_err()
        );
    }
    assert!(
        !laptop
            .confirmed_chair_action(
                true,
                &Request::SetChair {
                    committee: None,
                    senator: agent("lead"),
                    session: Default::default()
                }
            )
            .await
            .unwrap()
            .ok
    );
    let reply = laptop.confirmed_chair_action(verified, &req).await.unwrap();
    assert!(reply.ok, "{:?}", reply.error);
    check_presence(front.primary(), &project(), verified).await?;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn appointed_person_hosted_chair() -> anyhow::Result<()> {
    for verified in [false, true] {
        hosted_person(verified).await?;
    }
    Ok(())
}
async fn hosted_person(verified: bool) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    enable(&front).await;
    let shared = front.primary();
    let auth = shared
        .authorize_host_action(&SessionSelector::default())
        .await?;
    let reply: ipc::SpawnReply = serde_json::from_value(
        serde_json::json!({"session_id":"start","senator":"lead","committee":"studio"}),
    )?;
    assert!(shared.appoint_hosted_chair(&auth, &reply).await.is_err());
    super::personal_readers::CONFIRMED_CHAIR
        .scope((None, verified), shared.appoint_hosted_chair(&auth, &reply))
        .await?;
    assert!(
        shared
            .verified_chair_info(&project())
            .await?
            .appointment()
            .is_some()
    );
    check_presence(shared, &project(), verified).await?;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn appointed_cold_cache_binds_the_term() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    enable(&front).await;
    let shared = front.primary();
    let term = appoint(shared, "lead").await;
    lock(&shared.chairs).clear();
    let seq = shared.post_message(assignment(), None).await?.0.seq;
    let event = shared.fetch_event(&project(), seq).await?;
    assert_eq!(
        event.meta.get(meta::EXPECTED_APPOINTMENT),
        Some(&serde_json::json!(term))
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn appointed_startup_survives_unavailable_desk() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let desk = front.primary().personal.clone();
    let offline = async || {
        let transport: crate::client::LocalTransport = Arc::new(|request, _| {
            assert_eq!(
                request.method(),
                http::Method::GET,
                "cannot post while a missing term cannot be verified"
            );
            Box::pin(async {
                Ok(http::Response::builder()
                    .status(503)
                    .body(String::new())
                    .unwrap()
                    .into())
            })
        });
        test_front_configured(dir.path(), "studio", Some(transport), |common, _| {
            common.personal = desk.clone()
        })
        .await
    };
    let old = offline().await;
    super::verify_person(old.primary()).await?;
    assert!(!old.requires_appointed_reader());
    drop(old);
    enable(&front).await;
    drop(front);
    let restarted = offline().await;
    super::verify_person(restarted.primary()).await?;
    assert!(restarted.requires_appointed_reader());
    assert!(
        restarted
            .primary()
            .post_message(assignment(), None)
            .await
            .is_err()
    );
    assert!(
        restarted
            .chair_review()
            .await
            .unwrap_err()
            .message
            .contains("unknown")
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn appointed_personal_frame_marks_the_first_request() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let req = Request::Personal(ipc::PersonalRequest::Chairs);
    let frame = ipc::request_line(&dir.path().join("fixture"), &req).await?;
    let line = std::str::from_utf8(&frame)?
        .trim_end()
        .strip_suffix(ipc::READER_FIELD)
        .unwrap();
    assert_eq!(serde_json::from_str::<Request>(&format!("{line}}}"))?, req);
    Ok(())
}

#[tokio::test]
async fn appointed_resume_without_reconfirmation() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let shared = front.primary();
    shared
        .on_set_chair(
            &SessionSelector::default(),
            Some(project()),
            agent("lead"),
            None,
        )
        .await?;
    let change = appointment_request(shared, "lead").await;
    let me = shared.verified_me().await?;
    let scope = format!("{}:{}:{}", me.senate, me.person, me.epoch);
    shared
        .store
        .save_chair_rollout(&scope, std::slice::from_ref(&change))?;
    server
        .admin()
        .unwrap()
        .set_appointed_authority(true)
        .await?;
    let mut review = front.chair_review().await?;
    assert_eq!(serde_json::to_value(&review)?["pending"], true);
    // A resume never grants authority to a name supplied in the retry.
    review.chairs[0].chair = Some(agent("next"));
    assert!(!crate::app_confirmation::required(&Request::Personal(
        ipc::PersonalRequest::EnableChairs {
            reviewed: review.clone()
        }
    )));
    let result = front
        .confirmed_chair_action(
            true,
            &Request::Personal(ipc::PersonalRequest::EnableChairs { reviewed: review }),
        )
        .await
        .unwrap();
    assert!(result.ok);
    assert_eq!(
        shared
            .verified_chair_info(&project())
            .await?
            .appointment()
            .unwrap()
            .id,
        change.id
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn appointed_review_a_hundred_committees() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    for i in 1..100 {
        front
            .primary()
            .api
            .heartbeat(
                &format!("review-{i}").parse()?,
                &senate_core::api::Heartbeat {
                    dir: None,
                    branch: None,
                    hosted: None,
                    paused: false,
                    agent: agent("lead"),
                    sessions: 1,
                    cursor: Seq::ZERO,
                    left: false,
                },
            )
            .await?;
    }
    let start = std::time::Instant::now();
    let review = front.chair_review().await?;
    eprintln!(
        "100 committees {:?}, {} bytes",
        start.elapsed(),
        serde_json::to_vec(&review)?.len()
    );
    assert_eq!(review.chairs.len(), 100);
    server.shutdown().await?;
    Ok(())
}

pub(super) async fn check_presence(
    shared: &Shared,
    c: &CommitteeId,
    verified: bool,
) -> anyhow::Result<()> {
    let info = shared.verified_chair_info(c).await?;
    assert!(
        matches!(info.appointment().unwrap().basis,senate_core::AppointmentBasis::Speaker{session:false,unverified,..} if unverified!=verified)
    );
    for (locale, words) in [
        (Locale::En, "appointed without a human check"),
        (Locale::Zh, "未验证本人在场"),
    ] {
        assert_eq!(
            ipc::chair_authority(&info, locale).contains(words),
            !verified
        );
    }
    Ok(())
}

#[tokio::test]
async fn appointed_rollout_and_person_record_the_check() -> anyhow::Result<()> {
    for verified in [false, true] {
        let dir = tempfile::tempdir()?;
        let (server, mut front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
        front.user_presence_auth = verified;
        let front = Arc::new(front);
        let shared = front.primary();
        shared
            .on_set_chair(
                &SessionSelector::default(),
                Some(project()),
                agent("lead"),
                None,
            )
            .await?;
        enable_with(&front, verified).await;
        check_presence(shared, &project(), verified).await?;
        let set = |name: &str| Request::SetChair {
            session: Default::default(),
            committee: Some(project()),
            senator: agent(name),
        };
        let reply = front
            .confirmed_chair_action(verified, &set("next"))
            .await
            .unwrap();
        assert!(reply.ok, "{:?}", reply.error);
        check_presence(shared, &project(), verified).await?;
        #[cfg(target_os = "macos")]
        {
            let request = front.app_confirmations.accept_signed_app(set("lead"));
            let reply = front
                .dispatch_app_confirmation(request, None, verified)
                .await;
            assert!(reply.ok, "{:?}", reply.error);
            check_presence(shared, &project(), verified).await?;
        }
        // A paired device must still verify a Speaker action, regardless of
        // the host's local preference. Its own proof is what gets recorded.
        assert!(
            !front
                .remote_app_call(set("worker"), false, "phone")
                .await
                .ok
        );
        let reply = front.remote_app_call(set("worker"), true, "phone").await;
        assert!(reply.ok, "{:?}", reply.error);
        check_presence(shared, &project(), true).await?;
        server.shutdown().await?;
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn appointed_new_committee_records_the_check() -> anyhow::Result<()> {
    for verified in [false, true] {
        let dir = crate::testenv::short_tempdir()?;
        let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
        enable(&front).await;
        let shared = front.primary();
        let committee: CommitteeId = "new-project".parse()?;
        let order = super::desk_open::ChairOrder {
            cwd: dir.path().into(),
            runtime: Some(ipc::HostedRuntime::Claude),
            profile: None,
            alias: None,
            duty: Some("Coordinate the project and check every change before accepting it.".into()),
            prompt: None,
            model: Default::default(),
        };
        let opened = super::personal_readers::CONFIRMED_CHAIR
            .scope(
                (None, verified),
                Box::pin(shared.on_desk_open_committee(
                    &SessionSelector::default(),
                    committee.clone(),
                    order,
                )),
            )
            .await?;
        assert!(opened.chair.is_some());
        check_presence(shared, &committee, verified).await?;
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn appointed_review_detects_a_new_term_for_the_same_name_and_an_added_secretary()
-> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let shared = front.primary();
    server
        .admin()
        .unwrap()
        .set_appointed_authority(true)
        .await?;
    shared.verified_me().await?;
    let first = appoint(shared, "lead").await;
    let reviewed = front.chair_review().await?;
    appoint(shared, "next").await;
    assert_ne!(appoint(shared, "lead").await, first);
    let stale = |reviewed| Request::Personal(ipc::PersonalRequest::EnableChairs { reviewed });
    let reply = front
        .confirmed_chair_action(true, &stale(reviewed))
        .await
        .unwrap();
    assert!(reply.error.unwrap().message.contains("Chair list changed"));
    let reviewed = front.chair_review().await?;
    shared
        .personal
        .as_ref()
        .unwrap()
        .set_secretary_scope(senate_core::api::SetSecretaryScope {
            id: EventId::new(),
            secretary: agent("worker"),
            committees: vec![project()],
            expected: Some(Default::default()),
            acted_by: None,
            unverified: false,
        })
        .await?;
    let reply = front
        .confirmed_chair_action(true, &stale(reviewed))
        .await
        .unwrap();
    assert!(reply.error.unwrap().message.contains("Chair list changed"));
    server.shutdown().await?;
    Ok(())
}

#[cfg(unix)]
pub(super) fn first_task_input(
    home: &std::path::Path,
) -> anyhow::Result<super::host_policy::SpawnInput> {
    let repo = home.join("repo");
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(&repo)
            .status()?
            .success()
    );
    let file = Paths::new(home).senate_toml();
    let config = std::fs::read_to_string(&file)?;
    std::fs::write(
        &file,
        format!("{config}\n[worktrees]\ntrusted_repos = [{repo:?}]\n"),
    )?;
    Ok(super::host_policy::SpawnInput {
        runtime: Some(ipc::HostedRuntime::Claude),
        profile: None,
        committee: project(),
        alias: None,
        duty: Some(
            "Check the release candidate against the acceptance tests and report regressions."
                .into(),
        ),
        cwd: repo.into(),
        chair: false,
        secretary: false,
        prompt: Some("fixture-first-task".into()),
        model: Default::default(),
    })
}

#[cfg(unix)]
#[tokio::test]
async fn review_chair_current_watch() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let front = Arc::new(front);
    let (_tx, rx) = watch::channel(false);
    let (client, daemon) = crate::local::Stream::pair()?;
    let run = tokio::spawn(super::dispatch::serve_connection(front.clone(), daemon, rx));
    let client = ipc::IpcClient::from_stream(&dir.path().join("fixture"), client);
    let stream = client.watch(false, Duration::from_secs(3)).await?;
    let request = Request::Personal(ipc::PersonalRequest::EnableChairs {
        reviewed: front.chair_review().await?,
    });
    let reply = front.confirmed_chair_action(true, &request).await.unwrap();
    drop(stream);
    drop(_tx);
    run.await?;
    server.shutdown().await?;
    assert!(reply.ok, "{:?}", reply.error);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn review_chair_published() -> anyhow::Result<()> {
    recover_launch(true, false).await
}
#[cfg(unix)]
#[tokio::test]
async fn review_chair_generated() -> anyhow::Result<()> {
    recover_launch(false, false).await
}
#[cfg(unix)]
#[tokio::test]
async fn review_chair_duty() -> anyhow::Result<()> {
    recover_launch(false, true).await
}
#[cfg(unix)]
async fn recover_launch(interrupt: bool, duplicate_duty: bool) -> anyhow::Result<()> {
    let dir = crate::testenv::short_tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let shared = front.primary();
    enable(&front).await;
    appoint(shared, "lead").await;
    let caller = ipc::RemoteSpawnCaller::Session {
        senator: agent("lead"),
        committee: Some(project()),
        managed_acp: false,
    };
    let mut input = first_task_input(dir.path())?;
    if !duplicate_duty && !interrupt {
        input.duty = None;
    }
    let selector = SessionSelector::default();
    let launch = async |id: &str| {
        Box::pin(shared.on_spawn_attempt(&selector, Some(&caller), input.clone(), id)).await
    };
    let id = ipc::new_spawn_attempt_id();
    let db = rusqlite::Connection::open(Paths::new(dir.path()).state_db())?;
    if interrupt {
        db.execute_batch("CREATE TRIGGER fail_created BEFORE UPDATE ON spawn_attempts WHEN NEW.record LIKE '%Created%' BEGIN SELECT RAISE(ABORT,'interrupted receipt'); END;")?;
    }
    let error = launch(&id).await.unwrap_err();
    assert_eq!(shared.store.hosted_sessions()?.len(), 1);
    if interrupt {
        db.execute_batch("DROP TRIGGER fail_created;")?;
        let bound: serde_json::Value =
            serde_json::from_str(&shared.store.spawn_attempt(&id)?.unwrap())?;
        let session = &shared.store.hosted_sessions()?[0].0;
        assert_eq!(bound["phase"]["Bound"]["session_id"], session.session_id);
        assert!(bound["task"].is_string());
        assert!(bound["duty"].is_string());
        // The duty was committed but its local acknowledgement was lost.
        db.execute_batch("CREATE TRIGGER fail_duty BEFORE UPDATE ON spawn_attempts
            WHEN json_type(OLD.record, '$.duty') IS NOT NULL AND json_type(NEW.record, '$.duty') IS NULL
            BEGIN SELECT RAISE(ABORT,'interrupted duty receipt'); END;")?;
        let interrupted = launch(&id).await.unwrap_err();
        assert!(
            interrupted.message.contains("interrupted duty receipt"),
            "{interrupted:?}"
        );
        db.execute_batch("DROP TRIGGER fail_duty;")?;
        let page = shared.api.events(&project(), Seq::ZERO, None).await?;
        assert_eq!(
            page.events
                .iter()
                .filter(|e| e["id"] == bound["duty"])
                .count(),
            1
        );
    }
    if duplicate_duty {
        let other = ipc::new_spawn_attempt_id();
        let second = launch(&other).await?;
        assert!(second.request.is_some());
        assert!(
            second
                .warnings
                .iter()
                .any(|s| s.contains("duty was not set"))
        );
        assert_eq!(launch(&other).await?, second);
        assert_eq!(shared.store.hosted_sessions()?.len(), 2);
    } else {
        assert!(error.message.contains(&id), "{error:?}");
        // The fixture also refuses the first task once with 503.
        if interrupt {
            assert!(launch(&id).await.unwrap_err().message.contains(&id));
        }
        let reply = launch(&id).await?;
        assert!(reply.request.is_some());
        assert_eq!(launch(&id).await?, reply);
        assert_eq!(shared.store.hosted_sessions()?.len(), 1);
        let page = shared.api.events(&project(), Seq::ZERO, None).await?;
        assert_eq!(
            page.events
                .iter()
                .filter(|e| e["body"] == "fixture-first-task")
                .count(),
            1
        );
        if interrupt {
            assert_eq!(
                page.events
                    .iter()
                    .filter(|e| e["body"]
                        .as_str()
                        .is_some_and(|s| s.contains("Check the release candidate")))
                    .count(),
                1
            );
        }
    }
    server.shutdown().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn review_cf_413() -> anyhow::Result<()> {
    Box::pin(review_cf_queue(1)).await
}
#[cfg(unix)]
#[tokio::test]
async fn review_cf_lost() -> anyhow::Result<()> {
    Box::pin(review_cf_queue(2)).await
}
#[cfg(unix)]
#[tokio::test]
async fn review_cf_switch() -> anyhow::Result<()> {
    Box::pin(review_cf_queue(3)).await
}
#[cfg(unix)]
#[tokio::test]
async fn review_cf_return() -> anyhow::Result<()> {
    Box::pin(review_cf_queue(4)).await
}
#[cfg(unix)]
#[tokio::test]
async fn review_cf_bound() -> anyhow::Result<()> {
    Box::pin(review_cf_queue(5)).await
}
#[cfg(unix)]
async fn review_cf_queue(case: u8) -> anyhow::Result<()> {
    let dir = crate::testenv::short_tempdir()?;
    let (server, front) = Box::pin(rig(dir.path(), Arc::new(senate_log::MemoryStore::new()))).await;
    let s = front.primary();
    let c = project();
    let selector = SessionSelector::default();
    if case == 3 || case == 9 {
        Box::pin(s.on_set_chair(&selector, Some(c.clone()), agent("lead"), None)).await?;
    } else {
        Box::pin(enable(&front)).await;
        Box::pin(appoint(s, "lead")).await;
    }
    let caller = ipc::RemoteSpawnCaller::Session {
        senator: agent("lead"),
        committee: Some(c.clone()),
        managed_acp: false,
    };
    let mut input = first_task_input(dir.path())?;
    input.duty = None;
    input.prompt = Some(
        match case {
            1 => "reject-too-large",
            2 => "lost-after-commit",
            _ => "plain-task",
        }
        .into(),
    );
    let file = Paths::new(dir.path()).senate_toml();
    let config = std::fs::read_to_string(&file)?;
    std::fs::write(
        file,
        config.replace(
            "[worktrees]",
            "allow_agent_spawn_from = [\"studio\"]\n[worktrees]",
        ),
    )?;
    if case == 8 {
        input.duty = Some(
            "Check the release candidate against the acceptance tests and report regressions."
                .into(),
        );
    }
    if case == 9 {
        input.duty=Some("fixture-refuse check every build and all the acceptance reports for the release candidate.".into());
        input.prompt = Some("fixture-refuse task".into());
        for who in [None, Some(&caller)] {
            let id = ipc::new_spawn_attempt_id();
            let reply = Box::pin(s.on_spawn_attempt(&selector, who, input.clone(), &id)).await?;
            assert!(
                reply
                    .warnings
                    .iter()
                    .map(|w| w.matches("started").count())
                    .sum::<usize>()
                    <= 1
            );
            assert_eq!(reply.warnings.len(), 2);
            assert_eq!(
                Box::pin(s.on_spawn_attempt(&selector, who, input.clone(), &id)).await?,
                reply
            );
        }
        server.shutdown().await?;
        return Ok(());
    }
    let mut held = vec![];
    for n in 0..8 {
        held.push(
            s.reserve_worker(&c, &n.to_string(), "lead".into(), workers::Source::Agent)
                .await?,
        );
    }
    let id = ipc::new_spawn_attempt_id();
    let later = ipc::new_spawn_attempt_id();
    let id = if case == 6 { id.to_uppercase() } else { id };
    let first = Box::pin(s.on_spawn_attempt(&selector, Some(&caller), input.clone(), &id))
        .await
        .unwrap_err();
    assert_eq!(first.code, "worker_waiting");
    if case == 6 {
        server.shutdown().await?;
        assert!(
            serde_json::from_str::<serde_json::Value>(&first.message).is_ok(),
            "{}",
            first.message
        );
        return Ok(());
    }
    if case == 1 {
        input.prompt = Some("second-task".into());
        assert_eq!(
            Box::pin(s.on_spawn_attempt(&selector, Some(&caller), input.clone(), &later))
                .await
                .unwrap_err()
                .code,
            "worker_waiting"
        );
    }
    if case == 3 {
        Box::pin(enable(&front)).await;
    }
    if case == 4 {
        Box::pin(appoint(s, "next")).await;
        Box::pin(appoint(s, "lead")).await;
    }
    let db = rusqlite::Connection::open(Paths::new(dir.path()).state_db())?;
    if matches!(case, 5 | 10..=13) {
        db.execute_batch("CREATE TRIGGER stop_before_created BEFORE UPDATE ON spawn_attempts WHEN NEW.record LIKE '%Created%' BEGIN SELECT RAISE(ABORT,'interrupted'); END;")?;
    }
    drop(held);
    if case == 7 || case == 8 {
        let pair = Arc::new((
            if case == 7 { " spawned " } else { "plain-task" },
            tokio::sync::Notify::new(),
            tokio::sync::Notify::new(),
        ));
        let swap = async {
            pair.1.notified().await;
            assert_eq!(
                s.store.hosted_sessions().unwrap().len(),
                usize::from(case == 8)
            );
            Box::pin(appoint(s, "next")).await;
            Box::pin(appoint(s, "lead")).await;
            pair.2.notify_one();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(12), async {
            tokio::join!(
                CF_HOLD.scope(pair.clone(), Box::pin(s.drain_workers())),
                Box::pin(swap)
            )
        })
        .await?;
        result?;
    } else {
        Box::pin(s.drain_workers()).await?;
    }
    let record = || -> anyhow::Result<serde_json::Value> {
        Ok(serde_json::from_str(&s.store.spawn_attempt(&id)?.unwrap())?)
    };
    if case == 2 {
        Box::pin(appoint(s, "next")).await;
        Box::pin(appoint(s, "lead")).await;
    }
    if matches!(case, 11 | 13) {
        db.execute_batch("DROP TRIGGER stop_before_created;")?;
        let (session, host) = s.store.hosted_sessions()?.pop().unwrap();
        assert!(s.store.has_spawn_followup(&session.session_id)?);
        assert!(!s.store.claim_hibernation(&session, &host, true)?);
        assert!(s.store.claim_hibernation(&session, &host, false)?);
        let pause = s.store.paused(&session.agent)?.unwrap();
        s.store.mark_host_gone(&session.session_id, &host)?;
        assert!(s.store.transition_sleep(
            &pause,
            Some(if case == 13 {
                ipc::Hibernation::Failed
            } else {
                ipc::Hibernation::Hibernated
            })
        )?);
        Box::pin(s.resume_followups()).await?;
    }
    if case == 12 {
        db.execute("UPDATE spawn_attempts SET expires=1 WHERE id=?1", [&id])?;
        assert!(s.store.due_followups()?.contains(&id));
        s.store.settle_followup(&id, true)?;
        assert!(!s.store.due_followups()?.contains(&id));
        assert!(s.store.due_followup(&id)?.is_none());
        s.store.settle_followup(&id, false)?;
        assert!(s.store.due_followup(&id)?.is_none());
        server.shutdown().await?;
        return Ok(());
    }
    if case == 10 {
        db.execute_batch("DROP TRIGGER stop_before_created;")?;
        let (_, host) = s.store.hosted_sessions()?.pop().unwrap();
        let paths = Paths::new(dir.path());
        let root = crate::host::directory(&paths, &host);
        let owner = std::fs::File::open(root.join("owner"))?;
        owner.lock()?;
        std::fs::write(root.join("unpublished"), "")?;
        Box::pin(s.resume_followups()).await?;
        assert!(record()?["phase"]["Bound"].is_object());
        std::fs::remove_file(root.join("unpublished"))?;
        db.execute("UPDATE spawn_followups SET due=0 WHERE id=?1", [&id])?;
        Box::pin(s.resume_followups()).await?;
    }
    if case == 5 {
        assert!(record()?["phase"]["Bound"].is_object());
        db.execute_batch("DROP TRIGGER stop_before_created;")?;
        let (session, host) = s.store.hosted_sessions()?.pop().unwrap();
        let paths = Paths::new(dir.path());
        assert!(!crate::host::running(&paths, &host)?);
        std::fs::write(
            crate::host::directory(&paths, &host).join("unpublished"),
            "",
        )?;
        s.store.mark_host_gone(&session.session_id, &host)?;
    }
    for _ in 0..3 {
        Box::pin(s.drain_workers()).await?;
    }
    let page = s.api.events(&c, Seq::ZERO, None).await?;
    let bodies: Vec<_> = page
        .events
        .iter()
        .filter_map(|v| v["body"].as_str())
        .collect();
    if matches!(case, 5 | 13) {
        assert_eq!(
            bodies
                .iter()
                .filter(|b| b.contains("stopped before its first task"))
                .count(),
            1
        );
        if case == 13 {
            assert!(s.store.worker_hosts()?.is_empty());
            assert!(s.store.due_followup(&id)?.is_none());
        }
        assert!(!bodies.contains(&"plain-task"));
        let retry =
            Box::pin(s.on_spawn_attempt(&selector, Some(&caller), input.clone(), &id)).await?;
        assert!(retry.request.is_none());
        assert!(
            retry
                .warnings
                .iter()
                .any(|w| w.contains("stopped before its first task"))
        );
    }
    server.shutdown().await?;
    match case {
        10 | 11 => {
            assert_eq!(bodies.iter().filter(|b| **b == "plain-task").count(), 1);
            assert!(
                !bodies
                    .iter()
                    .any(|b| b.contains("stopped") || b.contains("not sent"))
            );
        }
        1 => assert!(bodies.contains(&"second-task")),
        2 => {
            assert!(record()?["phase"]["Created"]["request"].is_number());
            assert!(bodies.contains(&"lost-after-commit"));
            assert!(!bodies.iter().any(|b| b.contains("first task was not sent")));
        }
        3 | 4 => assert_eq!(record()?["phase"], "Withdrawn"),
        7 | 8 => {
            assert!(!bodies.contains(&"plain-task"));
            assert_eq!(
                bodies
                    .iter()
                    .filter(|b| b.contains("first task was not sent"))
                    .count(),
                1
            );
            assert_eq!(
                bodies
                    .iter()
                    .filter(|b| b.contains("Check the release candidate"))
                    .count(),
                usize::from(case == 8)
            );
        }
        _ => assert!(
            !bodies.contains(&"plain-task")
                || !record()?["phase"]["Created"]["warnings"]
                    .as_array()
                    .is_none_or(|a| a.is_empty())
        ),
    }
    Ok(())
}
#[cfg(unix)]
#[tokio::test]
async fn review_cf_waiting_json() -> anyhow::Result<()> {
    Box::pin(review_cf_queue(6)).await
}

tokio::task_local! {static CF_HOLD: Arc<(&'static str,tokio::sync::Notify,tokio::sync::Notify)>;}
tokio::task_local! {
    /// The server does not take what holds this text. Counts the tries.
    static AWAY: (&'static str, Arc<std::sync::atomic::AtomicUsize>);
}
#[cfg(unix)]
#[tokio::test]
async fn review_cf_start_swap() -> anyhow::Result<()> {
    Box::pin(review_cf_queue(7)).await
}
#[cfg(unix)]
#[tokio::test]
async fn review_cf_after_duty() -> anyhow::Result<()> {
    Box::pin(review_cf_queue(8)).await
}
#[cfg(unix)]
#[tokio::test]
async fn review_cf_off_refusals() -> anyhow::Result<()> {
    Box::pin(review_cf_queue(9)).await
}

#[cfg(unix)]
#[tokio::test]
async fn review_cf_publication_pending() -> anyhow::Result<()> {
    Box::pin(review_cf_queue(10)).await
}

#[cfg(unix)]
#[tokio::test]
async fn review_cf_sleep_during_followup() -> anyhow::Result<()> {
    Box::pin(review_cf_queue(11)).await
}
#[cfg(unix)]
#[tokio::test]
async fn review_cf_expired_followup_respects_backoff() -> anyhow::Result<()> {
    Box::pin(review_cf_queue(12)).await
}

#[tokio::test]
async fn one_person_decision_covers_only_one_request_in_both_modes() -> anyhow::Result<()> {
    let dir = crate::testenv::short_tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let shared = front.primary();
    for enabled in [false, true] {
        if enabled {
            enable(&front).await;
        }
        let root = shared.api.append(&assignment()).await?.event;
        let posted = shared
            .on_thread_mutate(
                &SessionSelector::default(),
                project(),
                root.seq,
                EventId::new(),
                Some(ipc::ReviewedTask::of(&root)),
                senate_core::api::ThreadOperation::Authorize { refuse: false },
            )
            .await?;
        let decision = shared.fetch_event(&project(), posted.seq).await?;
        let auth = ExecutionAuthPayload::grant_of(&decision).unwrap();
        assert_eq!(auth.target_event_id, Some(root.id));
        assert!(!decision.meta.contains_key("delegation_budget"));
        let next = shared.api.append(&assignment()).await?.event;
        assert!(ExecutionAuthPayload::of(&next).is_none());
    }
    server.shutdown().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn off_chair_starts_worker_with_a_pending_task_and_switch_guidance() -> anyhow::Result<()> {
    let dir = crate::testenv::short_tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let shared = front.primary();
    let selector = SessionSelector::default();
    shared
        .on_set_chair(&selector, Some(project()), agent("lead"), None)
        .await?;
    let caller = ipc::RemoteSpawnCaller::Session {
        senator: agent("lead"),
        committee: Some(project()),
        managed_acp: false,
    };
    let mut input = first_task_input(dir.path())?;
    input.prompt = Some("compile".into());
    let reply = Box::pin(shared.on_spawn_attempt(
        &selector,
        Some(&caller),
        input,
        &ipc::new_spawn_attempt_id(),
    ))
    .await?;
    let task = shared
        .fetch_event(&project(), reply.request.unwrap())
        .await?;
    assert!(ExecutionAuthPayload::of(&task).is_none());
    assert!(
        reply
            .warnings
            .iter()
            .any(|w| w.contains("senate desk chairs --enable")),
        "{:?}",
        reply.warnings
    );
    server.shutdown().await?;
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn single_task_approval_from_mac_paired_app_and_compute_node() -> anyhow::Result<()> {
    for enabled in [false, true] {
        let dir = crate::testenv::short_tempdir()?;
        let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
        if enabled {
            enable(&front).await;
        }
        let hub = Arc::new(front);
        let (node, _stop) = paired(&server, hub.clone(), dir.path()).await?;
        let s = hub.primary();
        server
            .admin()
            .unwrap()
            .set_chair(&project(), agent("lead"))
            .await?;
        let mandate = s
            .api
            .append(
                &NewEvent::new(
                    project(),
                    Kind::Request,
                    Address::senator(&agent("lead")),
                    "review",
                )
                .to(Address::senator(&agent("lead"))),
            )
            .await?
            .event;
        let shown = ipc::ReviewedTask::of(&mandate);
        assert_eq!(shown.chair, Some(agent("lead")));
        server
            .admin()
            .unwrap()
            .set_chair(&project(), agent("next"))
            .await?;
        for (machine, remote, cli) in [
            (&hub, false, false),
            (&hub, true, false),
            (&node, false, false),
            (&hub, false, true),
        ] {
            let root = hub.primary().api.append(&assignment()).await?.event;
            let request = |thread, reviewed| Request::ThreadMutate {
                reviewed,
                session: SessionSelector::default(),
                committee: project(),
                thread,
                id: EventId::new(),
                operation: senate_core::api::ThreadOperation::Authorize { refuse: false },
            };
            let send = |request| async move {
                if cli {
                    Box::pin(machine.dispatch_authorized(request)).await
                } else if remote {
                    Box::pin(machine.remote_app_call(request, true, "paired")).await
                } else {
                    let confirmed = machine.app_confirmations.accept_signed_app(request);
                    Box::pin(machine.dispatch_app_confirmation(confirmed, None, true)).await
                }
            };
            let mut changed = ipc::ReviewedTask::of(&root);
            changed.event = EventId::new();
            for (seq, review) in [
                (root.seq, None),
                (root.seq, Some(changed)),
                (mandate.seq, Some(shown.clone())),
            ] {
                let stale = send(request(seq, review)).await;
                assert_eq!(stale.error.unwrap().code, codes::CONFIRMATION_STALE);
            }
            let reply = send(request(root.seq, Some(ipc::ReviewedTask::of(&root)))).await;
            assert!(reply.ok, "{:?}", reply.error);
            let posted: ipc::Posted = serde_json::from_value(reply.result.unwrap())?;
            let event = hub.primary().fetch_event(&project(), posted.seq).await?;
            assert_eq!(
                ExecutionAuthPayload::grant_of(&event)
                    .unwrap()
                    .target_event_id,
                Some(root.id)
            );
            assert!(!event.meta.contains_key("delegation_budget"));
        }
        server.shutdown().await?;
    }
    Ok(())
}

/// `request`, asked at `front` from `origin`. `checked`: that machine asked the
/// person to confirm it.
#[cfg(unix)]
async fn asked(front: &Arc<Front>, origin: &'static str, checked: bool, request: Request) -> Reply {
    use approval_guard::{PRESENT, VERIFIED_ORIGIN};
    let served = Box::pin(front.dispatch_confirmed_host(request, checked));
    VERIFIED_ORIGIN
        .scope(origin, PRESENT.scope(checked, served))
        .await
}

/// While the command chain is on, the server takes what only the person decides
/// from nobody for their token alone. The daemon of its machine says that they
/// decide it, and whether somebody checked that they were there, also for what
/// a paired device or a compute node of theirs asks.
#[cfg(unix)]
#[tokio::test]
async fn the_server_hears_from_its_machine_that_the_person_decides() -> anyhow::Result<()> {
    for asks in [true, false] {
        Box::pin(person_decides(asks)).await?;
    }
    Ok(())
}

/// `asks`: this machine asks the person to confirm what they decide.
#[cfg(unix)]
async fn person_decides(asks: bool) -> anyhow::Result<()> {
    use senate_core::InPerson::{Unverified, Verified};

    let dir = crate::testenv::short_tempdir()?;
    let (server, mut front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    enable(&front).await;
    front.user_presence_auth = asks;
    let hub = Arc::new(front);
    let (node, _stop) = paired(&server, hub.clone(), dir.path()).await?;
    let shared = hub.primary();
    appoint(shared, "lead").await;

    let task = async || -> anyhow::Result<Event> {
        let alice = Address::senator(&agent("alice"));
        let asked = NewEvent::new(project(), Kind::Request, alice, "deploy")
            .to(Address::senator(&agent("lead")));
        Ok(shared.api.append(&asked).await?.event)
    };
    let decision = |task: &Event| Request::ThreadMutate {
        reviewed: Some(ipc::ReviewedTask::of(task)),
        session: SessionSelector::default(),
        committee: project(),
        thread: task.seq,
        id: EventId::new(),
        operation: senate_core::api::ThreadOperation::Authorize { refuse: false },
    };
    let how = async |reply: Reply| -> anyhow::Result<_> {
        assert!(reply.ok, "{:?}", reply.error);
        let posted: ipc::Posted = serde_json::from_value(reply.result.unwrap())?;
        let decided = shared.fetch_event(&project(), posted.seq).await?;
        Ok(decided.in_person())
    };
    // The chain is off: a compute node decides by itself, as it always has.
    let reply = asked(&node, "person-terminal", false, decision(&task().await?)).await;
    assert_eq!(how(reply).await?, None);

    server.admin().unwrap().set_command_chain(true).await?;
    // What the daemon does by itself comes as far as the server.
    let reply = hub.dispatch_authorized(decision(&task().await?)).await;
    let refused = reply.error.expect("nobody decided");
    assert_eq!(refused.code, codes::NOT_A_PERSON);
    assert!(refused.message.contains("Only the person decides this"));
    for (what, reply) in [
        (
            "session",
            asked(&hub, "session", false, decision(&task().await?)).await,
        ),
        (
            "unverified",
            asked(&hub, "unverified", false, decision(&task().await?)).await,
        ),
        // A compute node has the person's access too.
        (
            "node session",
            asked(&node, "session", false, decision(&task().await?)).await,
        ),
    ] {
        let refused = reply.error.unwrap_or_else(|| panic!("{what} decided"));
        assert_eq!(refused.code, codes::NOT_A_PERSON, "{what}: {refused:?}");
    }
    // The compute node could not ask them. This machine insists on it, or not.
    let reply = asked(&node, "person-terminal", false, decision(&task().await?)).await;
    if asks {
        let refused = reply.error.unwrap();
        assert!(refused.message.contains("Confirm this on the compute node"));
    } else {
        assert_eq!(how(reply).await?, Some(Unverified));
    }
    for (what, known, reply) in [
        (
            "terminal",
            Unverified,
            asked(&hub, "person-terminal", false, decision(&task().await?)).await,
        ),
        (
            "app",
            Verified,
            asked(&hub, "app", true, decision(&task().await?)).await,
        ),
        (
            "device",
            Verified,
            hub.remote_app_call(decision(&task().await?), true, "phone")
                .await,
        ),
        (
            "node",
            Verified,
            asked(&node, "person-terminal", true, decision(&task().await?)).await,
        ),
    ] {
        assert_eq!(how(reply).await?, Some(known), "{what}");
    }
    server.shutdown().await?;
    Ok(())
}

/// The same for what the person decides about how a committee works: agendas,
/// proposals and standing orders.
#[cfg(unix)]
#[tokio::test]
async fn the_person_governs_in_person_here_and_at_a_compute_node() -> anyhow::Result<()> {
    use senate_core::api::{OrderStateChange, OrderTokenAdmin, ProposalAction};
    use senate_core::{ProposalEffect, ProposalPayload, StandingOrderSpec};

    let dir = crate::testenv::short_tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    enable(&front).await;
    let hub = Arc::new(front);
    let (node, _stop) = paired(&server, hub.clone(), dir.path()).await?;
    let shared = hub.primary();
    appoint(shared, "lead").await;
    server.admin().unwrap().set_command_chain(true).await?;

    for (machine, order) in [(&hub, "watch"), (&node, "tidy")] {
        let order: senate_core::Name = order.parse()?;
        let spec: StandingOrderSpec = serde_json::from_value(serde_json::json!({
            "name": order,
            "title": "Look after the backlog",
            "prompt": "Say what needs doing.",
            "scope": {"kind": "advisory"},
            "schedule": {"cron": "0 0 1 1 *"},
            "intake": {"max_pending": 5},
            "state": "active",
        }))?;
        let payload = ProposalPayload {
            v: 1,
            title: "Look after the backlog".into(),
            resolution: "The chair looks after it".into(),
            effect: ProposalEffect::StandingOrder { spec },
            origin_order: None,
            origin_order_rev: None,
            matters: Vec::new(),
            supersedes: None,
        };
        let lead = Address::senator(&agent("lead"));
        let proposal = NewEvent::new(project(), Kind::Note, lead, "Why")
            .with_meta(meta::PROPOSAL, payload.value());
        let proposal = shared.api.append(&proposal).await?.event;
        let state = |change| Request::OrderStatePut {
            committee: project(),
            name: order.clone(),
            change,
        };
        for (request, theirs) in [
            (
                Request::AgendaPut {
                    committee: project(),
                    name: order.clone(),
                    title: "Backlog".into(),
                    state: Default::default(),
                    body: "Keep it short".into(),
                },
                true,
            ),
            (
                Request::ProposalResolve {
                    committee: project(),
                    root_seq: proposal.seq,
                    action: ProposalAction::Approve,
                    expected_revision: proposal.id.clone(),
                },
                true,
            ),
            (state(OrderStateChange::Pause), false),
            (state(OrderStateChange::Resume), true),
            (
                Request::OrderTokenManage {
                    committee: project(),
                    name: order.clone(),
                    admin: serde_json::from_value(serde_json::json!({
                        "action": "issue", "label": "ci",
                    }))?,
                },
                true,
            ),
            (
                Request::OrderTokenManage {
                    committee: project(),
                    name: order.clone(),
                    admin: OrderTokenAdmin::List,
                },
                false,
            ),
            (
                Request::OrderRunNow {
                    committee: project(),
                    name: order.clone(),
                    matters: vec![],
                },
                true,
            ),
        ] {
            assert_eq!(approval_guard::decided_in_person(&request), theirs);
            let what = request.op();
            if theirs {
                let refused = asked(machine, "session", false, request.clone()).await;
                let refused = refused
                    .error
                    .unwrap_or_else(|| panic!("{what} went through"));
                assert_eq!(refused.code, codes::NOT_A_PERSON, "{what}: {refused:?}");
            }
            let reply = asked(machine, "person-terminal", true, request).await;
            assert!(reply.ok, "{what}: {:?}", reply.error);
        }
    }
    server.shutdown().await?;
    Ok(())
}

/// Nobody checks the person at a compute node before they start a session on
/// the control plane, so its first task does not say that somebody did.
#[cfg(unix)]
#[tokio::test]
async fn a_task_given_from_a_compute_node_does_not_claim_a_check() -> anyhow::Result<()> {
    let dir = crate::testenv::short_tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let hub = Arc::new(front);
    let input = first_task_input(dir.path())?;
    let request = serde_json::json!({
        "op": "spawn", "runtime": "claude", "committee": project(), "cwd": input.cwd,
        "prompt": "Look after the backlog", "machine": "studio",
    });
    let (node, _stop) = paired(&server, hub.clone(), dir.path()).await?;
    let reply = asked(
        &node,
        "person-terminal",
        false,
        serde_json::from_value(request)?,
    )
    .await;
    assert!(reply.ok, "{:?}", reply.error);
    let started: ipc::SpawnReply = serde_json::from_value(reply.result.unwrap())?;
    let task = started.request.expect("a first task");
    let task = hub.primary().fetch_event(&project(), task).await?;
    assert_eq!(task.from, Address::senator(&agent("alice")));
    assert_eq!(task.in_person(), Some(senate_core::InPerson::Unverified));
    server.shutdown().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn failed_sleep_stops_followup_and_notifies_once() -> anyhow::Result<()> {
    Box::pin(review_cf_queue(13)).await
}

#[tokio::test]
async fn review_app_pending() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let s = front.primary();
    let admin = server.admin().unwrap();
    admin.set_chair(&project(), agent("lead")).await?;
    let change = appointment_request(s, "lead").await;
    let me = s.verified_me().await?;
    s.store.save_chair_rollout(
        &format!("{}:{}:{}", me.senate, me.person, me.epoch),
        &[change],
    )?;
    let pending = front.chair_review().await?;
    assert!(
        pending
            .chair_line(&pending.chairs[0], Locale::En)
            .contains("lead · will appoint as confirmed")
    );
    admin.set_chair(&project(), agent("next")).await?;
    let reviewed = front.chair_review().await?;
    assert!(reviewed.pending && !reviewed.enabled);
    assert_eq!(reviewed.chairs[0].chair, Some(agent("next")));
    let line = reviewed.chair_line(&reviewed.chairs[0], Locale::En);
    assert!(
        line.contains("lead · skipped")
            && line.contains("next")
            && line.contains("separate appointment"),
        "{line}"
    );
    assert_eq!(
        reviewed.chairs[0].source,
        Some(senate_core::ChairSource::Set)
    );
    let reply = front
        .confirmed_chair_action(
            true,
            &Request::Personal(ipc::PersonalRequest::EnableChairs { reviewed }),
        )
        .await
        .unwrap();
    assert!(reply.ok, "{:?}", reply.error);
    assert_eq!(reply.result, Some(serde_json::json!([project()])));
    assert!(
        s.verified_chair_info(&project())
            .await?
            .appointment()
            .is_none()
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn review_app_late_committee() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let s = front.primary();
    let admin = server.admin().unwrap();
    admin.set_chair(&project(), agent("lead")).await?;
    let reviewed = front.chair_review().await?;
    assert_eq!(reviewed.chairs.len(), 1);
    let request = Request::Personal(ipc::PersonalRequest::EnableChairs { reviewed });
    let pair = Arc::new((
        "/v1/joints",
        tokio::sync::Notify::new(),
        tokio::sync::Notify::new(),
    ));
    let other: CommitteeId = "second".parse()?;
    let add = async {
        pair.1.notified().await;
        s.api
            .heartbeat(
                &other,
                &senate_core::api::Heartbeat {
                    agent: agent("next"),
                    dir: None,
                    branch: None,
                    hosted: None,
                    paused: false,
                    sessions: 1,
                    cursor: Seq::ZERO,
                    left: false,
                },
            )
            .await
            .unwrap();
        admin.set_chair(&other, agent("next")).await.unwrap();
        assert!(s.verified_me().await.unwrap().committees.contains(&other));
        pair.2.notify_one();
    };
    let (r, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            CF_HOLD.scope(
                pair.clone(),
                Box::pin(front.confirmed_chair_action(true, &request))
            ),
            add
        )
    })
    .await?;
    let r = r.unwrap();
    assert!(r.error.unwrap().message.contains("Chair list changed"));
    assert!(s.verified_chair_info(&other).await?.appointment().is_none());
    assert!(
        s.verified_chair_info(&project())
            .await?
            .appointment()
            .is_none()
    );
    server.shutdown().await?;
    Ok(())
}
