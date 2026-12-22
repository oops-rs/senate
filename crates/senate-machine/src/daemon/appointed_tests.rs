//! Synthetic local Speaker and workers. No terminal, login keychain or live model.
use super::machines::tests::test_front_configured;
use super::*;
use senate_core::{Administration, ExecutionAuthPayload, Principal, RosterConfig, SeatedAgent};

fn agent(id: &str) -> SenatorName {
    id.parse().unwrap()
}
fn project() -> CommitteeId {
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

async fn rig(
    home: &std::path::Path,
    store: Arc<senate_log::MemoryStore>,
) -> (senate_server::Running, Front) {
    rig_counted(home, store, Arc::default(), "alice", false).await
}

async fn rig_counted(
    home: &std::path::Path,
    store: Arc<senate_log::MemoryStore>,
    reads: Arc<std::sync::atomic::AtomicUsize>,
    speaker: &str,
    second_owner: bool,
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
    let server =
        senate_server::Server::builder(senate_server::ServerConfig::new(roster, vec![]), store)
            .local_person(alice)
            .with_administration(Administration::ServicesAndGovernance)
            .start()
            .await
            .unwrap();
    let routes = server.local_bridge.clone().unwrap();
    let desk = routes.personal().unwrap().clone();
    let local: crate::client::LocalTransport = Arc::new(move |request| {
        if request.method().as_str() == "GET" {
            reads.fetch_add(1, Ordering::SeqCst);
        }
        let routes = routes.clone();
        Box::pin(async move { routes.send(request).await })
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

async fn enable(front: &Front) {
    let reviewed = front.chair_review().await.unwrap();
    let reply = front
        .confirmed_chair_action(&Request::Personal(ipc::PersonalRequest::EnableChairs {
            reviewed,
        }))
        .await
        .unwrap();
    assert!(reply.ok, "{:?}", reply.error);
    assert_eq!(reply.result, Some(serde_json::json!([])));
}

async fn appoint(shared: &Shared, name: &str) -> EventId {
    let _lock = shared.chair_change(&project()).await;
    shared
        .appoint_current(&project(), &agent(name), None)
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
            .confirmed_chair_action(&Request::SetChair {
                session: selector,
                committee: Some(c.clone()),
                senator: agent("next")
            })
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
        assert!(permit.expires_at.is_none());
        assert!(permit.allows(
            &event,
            &agent("worker"),
            &shared.config.person,
            chrono::Utc::now()
        ));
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
    assert!(shared.appoint_confirmed(reviewed).await.is_err());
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
    let first = shared.appoint_confirmed(request.clone()).await.unwrap();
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
    let retry = shared.appoint_confirmed(request).await.unwrap();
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
        format!("{config}\n[worktrees]\ntrusted_repos = [{repo:?}]\n"),
    )?;
    let input = super::host_policy::SpawnInput {
        runtime: Some(ipc::HostedRuntime::Claude),
        profile: None,
        committee: c.clone(),
        alias: None,
        duty: Some(
            "Check the release candidate against the acceptance tests and report regressions."
                .into(),
        ),
        cwd: repo.into(),
        chair: false,
        secretary: false,
        prompt: Some("first".into()),
        model: Default::default(),
    };
    let id = ipc::new_spawn_attempt_id();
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
            &shared.config.person,
            chrono::Utc::now()
        ));
    }
    appoint(shared, "next").await;
    appoint(shared, "lead").await;
    assert!(
        shared
            .on_ask(&chair_selector, followup("late"))
            .await
            .is_err()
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

#[tokio::test]
async fn appointed_review_blocks_old_clients_and_skips_changed_chairs() {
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
    let request = Request::Personal(ipc::PersonalRequest::EnableChairs {
        reviewed: front.chair_review().await.unwrap(),
    });
    let legacy = front.legacy_reader();
    assert!(!front.confirmed_chair_action(&request).await.unwrap().ok);
    assert!(!front.requires_appointed_reader());
    drop(legacy);
    set("next").await;
    let reply = front.confirmed_chair_action(&request).await.unwrap();
    assert!(reply.ok, "{:?}", reply.error);
    assert_eq!(reply.result, Some(serde_json::json!(["studio"])));
    let info = shared.verified_chair_info(&project()).await.unwrap();
    assert_eq!(info.chair, Some(agent("next")));
    assert!(info.appointment().is_none());
    assert!(!front.confirmed_chair_action(&request).await.unwrap().ok);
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
        let mut restart = Box::pin(shared.check_appointment(&c, restored.as_ref()));
        assert!(futures::poll!(&mut restart).is_pending());
        let mut dispatch = Box::pin(shared.check_appointment(&c, Some(&term)));
        let mut wake = Box::pin(shared.check_appointment(&c, saved.as_ref()));
        assert!(futures::poll!(&mut dispatch).is_pending());
        assert!(futures::poll!(&mut wake).is_pending());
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
                .appoint_current(&c, &agent("next"), None)
                .await
                .unwrap();
            if change == "return" {
                shared
                    .appoint_current(&c, &agent("lead"), None)
                    .await
                    .unwrap();
            }
        }
        drop(lock);
        assert!(restart.await.is_err());
        assert!(dispatch.await.is_err());
        assert!(wake.await.is_err());
    }
    server.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn appointed_prompt_is_bound_to_the_launch_and_exact_wait() -> anyhow::Result<()> {
    use crate::approvals::{AcpRequest, Decision};
    use crate::delivery::acp::{Receipt, SocketRequest, write_json};
    use crate::state::{HostedRegistration, SessionUpsert};
    let dir = crate::testenv::short_tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let shared = front.primary();
    enable(&front).await;
    let term = appoint(shared, "lead").await;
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
    shared
        .store
        .upsert_session(&upsert("lead", "lead", Runtime::Claude))?;
    shared.store.join_session("lead", &c)?;
    let selector = SessionSelector {
        session_id: Some("lead".into()),
        claude_pid: None,
    };
    let mut owners = Vec::new();
    for (seq, name, appointment) in [
        (1, "lead", Some(&term)),
        (2, "worker", None),
        (4, "foreign", Some(&term)),
        (3, "worker", Some(&term)),
    ] {
        let id = EventId::new();
        let path = crate::host::directory(&Paths::new(dir.path()), &id);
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
                Some("Edit".into())
            ));
            state.notices[0].seq = Some(Seq(seq));
            true
        })?;
        if seq != 3 {
            assert!(
                shared
                    .chair_prompt(&selector, Seq(seq), true)
                    .await
                    .is_err()
            );
        }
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
            Some(Address::senator(&agent("lead")).in_text())
        );
        assert_eq!(answer.permission, 3);
        assert_eq!(answer.decision, Decision::Allow);
        write_json(stream.get_mut(), &Receipt::Answered(answer.decision))
            .await
            .unwrap();
    };
    let respond = async {
        let reply = shared.chair_prompt(&selector, Seq(3), true).await.unwrap();
        assert!(!reply.audit_pending);
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(respond, receive);
    })
    .await?;
    assert!(shared.chair_prompt(&selector, Seq(3), false).await.is_err());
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
    assert!(front.chair_review().await.is_err());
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
                senate_core::AppointmentBasis::Speaker { session: true, .. }
            ));
        }
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn appointed_rollout_reopens_the_confirmed_row_after_restart() -> anyhow::Result<()> {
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
    drop(front);
    server.shutdown().await?;
    let (server, front) = rig(dir.path(), store).await;
    let shared = front.primary();
    super::verify_person(shared).await?;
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
    drop(io);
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
            .confirmed_chair_action(&Request::Personal(ipc::PersonalRequest::EnableChairs {
                reviewed
            }))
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
            .confirmed_chair_action(&Request::Personal(ipc::PersonalRequest::EnableChairs {
                reviewed
            }))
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
