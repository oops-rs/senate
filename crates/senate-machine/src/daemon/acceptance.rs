//! Standalone loopback acceptance rehearsal. See scripts/acceptance/README.md.
use super::*;
use crate::ipc::PersonalLine;
use senate_core::{
    Administration, ConferenceSeatInput, ExecutionAuthMode, ExecutionAuthPayload, Principal,
    RosterConfig, SeatedAgent,
    personal::{DispatchIntent, DispatchReceipt, PersonalPolicy},
    secretary_work::{
        SecretaryWorkOp, SecretaryWorkReply, SecretaryWorkRequest, SetSecretarySession,
    },
};
use senate_log::LogStore;
use senate_server::{Running, Server, ServerConfig};

fn secretary() -> SenatorName {
    agent::session_name(Runtime::Codex, "secretary")
}

fn work(operation: SecretaryWorkOp) -> SecretaryWorkRequest {
    SecretaryWorkRequest {
        actor: secretary(),
        principal: Some("alice".parse().unwrap()),
        operation,
    }
}

async fn start(store: Arc<dyn LogStore>, chairs: &[SenatorName]) -> anyhow::Result<Running> {
    let person: Name = "alice".parse()?;
    let roster = RosterConfig {
        principals: vec![Principal::new(person.clone())],
        agents: chairs
            .iter()
            .cloned()
            .chain([secretary()])
            .map(|id| SeatedAgent::new(id, person.clone()))
            .collect(),
        ..Default::default()
    };
    Ok(Server::builder(ServerConfig::new(roster, vec![]), store)
        .local_person(person)
        .with_administration(Administration::ServicesAndGovernance)
        .personal_policy(PersonalPolicy {
            enabled: true,
            ..Default::default()
        })
        .start()
        .await?)
}

async fn studio(dir: tempfile::TempDir, server: &Running) -> anyhow::Result<Hub> {
    let bridge = server.local_bridge.clone().unwrap();
    let desk = bridge.personal().unwrap().clone();
    let local: crate::client::LocalTransport = Arc::new(move |request| {
        let bridge = bridge.clone();
        Box::pin(async move { bridge.send(request).await })
    });
    let front = Arc::new(
        test_front_configured(
            &dir.path().join("home"),
            "studio",
            Some(local),
            |common, config| {
                config.token.clear();
                config.personal_dispatch.enabled = true;
                common.personal = Some(Arc::new(desk));
            },
        )
        .await,
    );
    *lock(&front.primary().senate) = Some((
        SenatePath::top("studio".parse()?)?,
        People::new(["alice".parse()?]),
    ));
    let (service, listener) = Service::for_test(&dir.path().join("remote")).await?;
    front.publish_remote(service.clone());
    let (stop, shutdown) = watch::channel(false);
    tokio::spawn(service.clone().serve(listener, front.clone(), shutdown));
    Ok(Hub {
        dir,
        front,
        service,
        _stop: stop,
    })
}

fn host_secretary(shared: &Shared) -> anyhow::Result<(Session, EventId)> {
    let id = EventId::new();
    let native = SessionUpsert {
        session_id: "secretary".into(),
        cwd: shared.home.clone(),
        git_root: None,
        branch: None,
        inferred_committee: None,
        socket: None,
        token: None,
        claude_pid: None,
        transcript_path: None,
        ancestor_pids: vec![],
        runtime: Runtime::Codex,
        agent: secretary(),
        agent_source: AgentSource::Session,
    };
    let session = shared.store.register_hosted_session(
        &native,
        &id,
        &"office".parse()?,
        crate::state::HostedRegistration {
            review_mode: None,
            cursor: None,
            model: &Default::default(),
            private_codex: true,
            project: Default::default(),
        },
    )?;
    let owner = kernel_process::BoundProcess::capture(
        kernel_process::inspect(std::process::id())
            .unwrap()
            .identity,
    )
    .unwrap();
    shared
        .store
        .claim_native_process("secretary", &owner, false)?;
    let cx = shared.home.join("cx").join(id.to_string());
    std::fs::create_dir_all(&cx)?;
    std::fs::write(cx.join("owner"), serde_json::to_vec(&owner)?)?;
    Ok((session, id))
}

async fn census(
    label: &str,
    shared: &Shared,
    store: &dyn LogStore,
    expected: [usize; 6],
) -> anyhow::Result<()> {
    let SecretaryWorkReply::List { items, next: None } = shared
        .api
        .secretary_work(&work(SecretaryWorkOp::List { after: None }))
        .await?
    else {
        bail!("incomplete work list")
    };
    let rooms = shared.api.list_conferences().await?.conferences;
    let mut roots = 0;
    let mut answers = 0;
    let mut slots = 0;
    let desk = shared.personal.as_ref().unwrap();
    let grants = desk.receipts().await?;
    assert_eq!(grants.len(), 3);
    for grant in grants {
        slots += grant.bound as usize;
        let events = store.read(&grant.grant.committee, Seq::ZERO, 1000).await?;
        assert!(events.len() < 1000);
        let mut spent = BTreeSet::new();
        for event in &events {
            if let Some(auth) = ExecutionAuthPayload::of(event)
                && let ExecutionAuthMode::PersonalSecretary { grant_id, slot, .. } = auth.mode
            {
                assert!(event.thread.is_none());
                assert_eq!(grant_id, grant.grant.id);
                assert!(slot < grant.grant.max_requests && spent.insert(slot));
                roots += 1;
            }
        }
        assert_eq!(spent.len(), grant.submitted as usize);
        assert_eq!(grant.submitted, grant.bound);
        answers += events
            .iter()
            .filter(|event| event.kind == Kind::Answer)
            .count();
    }
    let counts = [
        items.len(),
        roots,
        rooms.len(),
        rooms.iter().map(|r| r.seats.len()).sum(),
        answers,
        slots,
    ];
    println!("census {label} items roots rooms seats answers bound {counts:?}");
    assert_eq!(counts, expected);
    assert_eq!(desk.dispatched().await?.len(), roots);
    Ok(())
}

async fn consume(desk: &dyn PersonalDesk, roots: &[DispatchReceipt]) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();
    for _ in roots {
        let pending = desk.replies(&[secretary()]).await?;
        let [reply] = pending.as_slice() else {
            bail!("expected one pending reply per secretary")
        };
        let root = roots
            .iter()
            .find(|r| r.committee == reply.committee && r.root == reply.root)
            .unwrap();
        assert!(seen.insert(root.event.clone()));
        let delivery = desk
            .claim_reply(reply, Some(&"office".parse()?))
            .await?
            .unwrap();
        assert!(delivery.readable());
        println!(
            "evidence {} #{} answer #{} slot {}",
            root.committee, root.root, reply.seq, root.slot
        );
        delivery.acknowledge().await?;
    }
    assert!(desk.replies(&[secretary()]).await?.is_empty());
    Ok(())
}

fn serve_local(front: Arc<Front>) -> anyhow::Result<DaemonHandle> {
    let socket = front.primary().home.join("studio.sock");
    let listener = crate::local::Listener::bind(&socket)?;
    let (shutdown, rx) = watch::channel(false);
    Ok(DaemonHandle {
        tasks: vec![tokio::spawn(serve_ipc(front.clone(), listener, rx))],
        front,
        socket,
        shutdown,
    })
}

#[tokio::test]
#[ignore = "isolated acceptance run via scripts/acceptance/run.sh"]
async fn channel_rehearsal() -> anyhow::Result<()> {
    senate_keystore::keychain::use_fake();
    let home = tempfile::tempdir()?;
    let url = format!("sqlite:{}", home.path().join("log.db").display());
    let store = senate_log::connect(&url).await?;
    let chairs = ["red", "green", "blue"].map(|s| s.parse::<SenatorName>().unwrap());
    let projects = ["alpha", "beta", "gamma"].map(|s| s.parse::<CommitteeId>().unwrap());
    let server = start(store.clone(), &chairs).await?;
    let hub = studio(tempfile::tempdir()?, &server).await?;
    let front = &hub.front;
    let daemon = serve_local(front.clone())?;
    let shared = front.primary();
    let admin = server.admin().unwrap();
    admin
        .append(NewEvent::new(
            "office".parse()?,
            Kind::Note,
            Address::senator(&secretary()),
            "ready",
        ))
        .await?;
    let mut locks = vec![];
    let mut lines = vec![];
    for (project, chair) in projects.iter().zip(&chairs) {
        admin
            .append(NewEvent::new(
                project.clone(),
                Kind::Note,
                Address::senator(chair),
                "ready",
            ))
            .await?;
        admin.set_chair(project, chair.clone()).await?;
        locks.push(intake::tests::hosted_named(
            &shared.home,
            shared,
            chair,
            project,
            &chair.to_string(),
        )?);
        lines.push(PersonalLine {
            committee: project.clone(),
            secretary: secretary(),
            expires_at: chrono::Utc::now() + chrono::TimeDelta::hours(1),
            max_requests: if project == &projects[0] { 2 } else { 1 },
            max_children: 0,
        });
    }
    let (session, host) = host_secretary(shared)?;
    shared
        .api
        .set_secretary_session(
            &"alice".parse()?,
            &SetSecretarySession {
                senator: secretary(),
                appointed: true,
            },
        )
        .await?;
    let laptop_home = tempfile::tempdir()?;
    let (node, link, stop) = node_daemon(&hub, laptop_home.path()).await;
    until_linked(&link, true).await;
    hub.until("node", |h| h.front.machines().online("laptop"))
        .await;
    let machines: MachinesReply = ask_node(&node, Request::Machines).await;
    assert_eq!(machines.machines.len(), 2);
    // Model a previously confirmed batch inside the fixture. No UI response.
    let (plan, _) = front.plan_personal(&lines, "rehearsal").await?;
    let grants = front.issue_personal(plan).await?;
    assert_eq!(grants.len(), 3);
    // TODO: replace direct team creation with the outside handover and acceptance.
    let item = EventId::new();
    shared
        .api
        .secretary_work(&work(SecretaryWorkOp::Create {
            id: item.clone(),
            title: "review".into(),
            thread: None,
        }))
        .await?;
    let socket = laptop_home.path().join("node.sock");
    let listener = crate::local::Listener::bind(&socket)?;
    let (quit, rx) = watch::channel(false);
    let ipc_task = tokio::spawn(crate::daemon::serve_ipc(node.clone(), listener, rx));
    for reuse in [false, true] {
        let mut times = vec![];
        let mut client = None;
        for _ in 0..40 {
            let start = std::time::Instant::now();
            if !reuse || client.is_none() {
                client = Some(ipc::IpcClient::connect(&socket, WAIT).await?);
            }
            let pong: ipc::Pong = client.as_mut().unwrap().call(&Request::Ping, WAIT).await?;
            times.push(start.elapsed().as_micros());
            assert_eq!(pong.pid, std::process::id());
        }
        times.sort();
        println!(
            "ping reuse={reuse} calls={} p50_us={} p95_us={}",
            times.len(),
            times[19],
            times[37]
        );
    }
    census("client-stop", shared, &*store, [1, 0, 0, 0, 0, 0]).await?;
    drop(stop);
    hub.until("node offline", |h| !h.front.machines().online("laptop"))
        .await;
    census("node-offline", shared, &*store, [1, 0, 0, 0, 0, 0]).await?;
    let selector = SessionSelector {
        session_id: Some("secretary".into()),
        claude_pid: None,
    };
    let request = |index: usize, body: &str| Request::PersonalDispatch {
        session: selector.clone(),
        intent: DispatchIntent {
            operation: EventId::new(),
            item: item.clone(),
            grant: grants[index].grant.id.clone(),
            body: body.into(),
            repeat_of: None,
        },
    };
    let send = |req| front.personal_work(Some(std::process::id()), req);
    let first = request(0, "review");
    let blocked = send(first.clone()).await.unwrap_err();
    assert!(blocked.message.contains("offline"), "{blocked:?}");
    // Reconnect the same registered node.
    let (resume, shutdown) = watch::channel(false);
    let handler = Arc::new(crate::daemon::node_mode::FrontNode::new(
        node.clone(),
        "studio".into(),
    ));
    tokio::spawn(NodeConnector::new(link.client.clone(), handler).run(shutdown));
    hub.until("node back", |h| h.front.machines().online("laptop"))
        .await;
    drop(send(first.clone()).await?);
    census("lost-receipt", shared, &*store, [1, 1, 0, 0, 0, 1]).await?;
    let (a, b) = tokio::join!(send(first.clone()), send(first.clone()));
    let receipt = |v: serde_json::Value| -> DispatchReceipt {
        assert_eq!(v["linked"], true);
        serde_json::from_value(v["receipt"].clone()).unwrap()
    };
    let root = receipt(a?);
    assert_eq!(root, receipt(b?));
    assert!(root.replayed);
    census("concurrent", shared, &*store, [1, 1, 0, 0, 0, 1]).await?;
    assert_eq!(root, receipt(send(first.clone()).await?));
    census("repeat", shared, &*store, [1, 1, 0, 0, 0, 1]).await?;
    let second = request(1, "review");
    let (left, right) = tokio::join!(send(second.clone()), send(second));
    let (left, right) = (receipt(left?), receipt(right?));
    assert_eq!(left.event, right.event);
    assert_ne!(left.replayed, right.replayed);
    census("concurrent-new", shared, &*store, [1, 2, 0, 0, 0, 2]).await?;
    let sent = vec![root, left, receipt(send(request(2, "review")).await?)];
    let seats = projects[..2]
        .iter()
        .map(|c| ConferenceSeatInput {
            target: Locator::on(c.clone(), Address::Chair),
        })
        .collect();
    let room = shared
        .on_conference_convene(
            &selector,
            "review".into(),
            seats,
            vec![],
            Default::default(),
            None,
        )
        .await?;
    println!("room {}", room.id);
    for i in 0..2 {
        let chair = SessionSelector {
            session_id: Some(chairs[i].to_string()),
            claude_pid: None,
        };
        shared
            .on_conference_rsvp(
                &chair,
                room.id.clone(),
                senate_core::ConferenceRsvpAction::Attend {
                    target: Some(Locator::on(projects[i].clone(), Address::Chair)),
                    participant: None,
                },
            )
            .await?;
    }
    let opened = shared
        .on_conference_start(&selector, room.id.clone())
        .await?;
    assert_eq!(opened.state, senate_core::ConferenceState::InSession);
    census("conference", shared, &*store, [1, 3, 1, 2, 0, 3]).await?;
    let desk = shared.personal.as_ref().unwrap();
    let answer = async |r: &DispatchReceipt, i: usize| -> anyhow::Result<()> {
        admin
            .append(
                NewEvent::new(
                    r.committee.clone(),
                    Kind::Answer,
                    Address::senator(&chairs[i % 3]),
                    format!("evidence {i}"),
                )
                .in_thread(r.root),
            )
            .await?;
        Ok(())
    };
    for (i, root) in sent.iter().enumerate() {
        answer(root, i).await?;
    }
    consume(desk.as_ref(), &sent).await?;
    let repair = receipt(send(request(0, "repair finding")).await?);
    let err = send(request(0, "over quota")).await.unwrap_err();
    assert!(err.message.contains("used up"), "{err:?}");
    census("quota", shared, &*store, [1, 4, 1, 2, 3, 4]).await?;
    assert!(shared.store.begin_hibernation(&session, &host)?);
    shared.recover_hibernation()?;
    let paused = shared.store.paused(&secretary())?.unwrap();
    assert_eq!(paused.phase, Some(crate::ipc::Hibernation::Hibernated));
    answer(&repair, 3).await?;
    let expected = [1, 4, 1, 2, 4, 4];
    census("asleep", shared, &*store, expected).await?;
    drop(quit);
    within(ipc_task).await?;
    drop(resume);
    within(daemon.shutdown()).await;
    let Hub {
        dir,
        front,
        service,
        _stop,
    } = hub;
    drop((_stop, front, service));
    server.shutdown().await?;
    store.close().await?;
    let store = senate_log::connect(&url).await?;
    let server = start(store.clone(), &chairs).await?;
    let hub = studio(dir, &server).await?;
    let daemon = serve_local(hub.front.clone())?;
    assert_eq!(
        hub.front
            .primary()
            .store
            .paused(&secretary())?
            .unwrap()
            .phase,
        Some(crate::ipc::Hibernation::Hibernated)
    );
    census("restart", hub.front.primary(), &*store, expected).await?;
    let desk = hub.front.primary().personal.as_ref().unwrap();
    let shared = hub.front.primary();
    let paused = shared.store.paused(&secretary())?.unwrap();
    assert!(shared.store.transition_sleep(&paused, None)?);
    host_secretary(shared)?;
    consume(desk.as_ref(), &[repair]).await?;
    census("awake", shared, &*store, expected).await?;
    assert_eq!(
        hub.front
            .primary()
            .api
            .list_conferences()
            .await?
            .conferences[0]
            .id,
        room.id
    );
    for grant in &grants {
        let revoked = hub
            .front
            .personal(ipc::PersonalRequest::Revoke {
                grant: grant.grant.id.clone(),
            })
            .await?;
        assert!(matches!(
            revoked[0].line,
            senate_core::personal::LineState::Revoked { .. }
        ));
    }
    let history = hub.front.personal(ipc::PersonalRequest::View).await?;
    assert_eq!(history.len(), 3);
    assert!(
        history
            .iter()
            .all(|g| matches!(g.line, senate_core::personal::LineState::Revoked { .. }))
    );
    census("revoked", shared, &*store, expected).await?;
    println!(
        "personal_actor_checks={} fake_keychain_reads={} fake_prompts=0",
        crate::daemon::secretary_work::ACTOR_CHECKS.load(Ordering::Relaxed),
        senate_keystore::keychain::read_count()
    );
    within(daemon.shutdown()).await;
    server.shutdown().await?;
    Ok(())
}
