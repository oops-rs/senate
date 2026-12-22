//! Standalone loopback acceptance rehearsal. See scripts/acceptance/README.md.
use super::*;
use crate::ipc::PersonalLine;
use senate_core::{
    Administration, ConferenceSeatInput, ExecutionAuthMode, ExecutionAuthPayload, Principal,
    RosterConfig, SeatedAgent,
    conference::{InviteDelivery, KeyedConference, KeyedOutcome},
    handover::{
        self, Decision, Goal, HandoverReceipt, HandoverSource, HandoverState, HandoverStatus,
        Progress, Review, ReviewReceipt,
    },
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
            .chain([secretary(), outside(A), outside(B)])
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

async fn studio(
    dir: tempfile::TempDir,
    server: &Running,
    service: Arc<Service>,
    socket: &std::net::TcpListener,
) -> anyhow::Result<(Hub, JoinHandle<anyhow::Result<()>>)> {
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
    let listener = tokio::net::TcpListener::from_std(socket.try_clone()?)?;
    front.publish_remote(service.clone());
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(service.clone().serve(listener, front.clone(), shutdown));
    Ok((
        Hub {
            dir,
            front,
            service,
            _stop: stop,
        },
        task,
    ))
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

type Counts = [usize; 6];

#[derive(Default)]
struct History {
    changes: Vec<Counts>,
    audit_time: Duration,
}

impl History {
    async fn check(
        &mut self,
        label: &str,
        shared: &Shared,
        store: &dyn LogStore,
        expected: Counts,
    ) -> anyhow::Result<()> {
        let clock = std::time::Instant::now();
        let intake = store.read(&"intake".parse()?, Seq::ZERO, 1000).await?;
        assert!(intake.len() < 1000);
        assert_eq!(
            intake
                .iter()
                .filter(|e| e.meta.contains_key(handover::ROOT))
                .count(),
            1
        );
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
        let mut invitations = BTreeSet::new();
        let desk = shared.personal.as_ref().unwrap();
        let grants = desk.receipts().await?;
        assert_eq!(grants.len(), 3);
        for grant in grants {
            slots += grant.bound as usize;
            let events = store.read(&grant.grant.committee, Seq::ZERO, 1000).await?;
            assert!(events.len() < 1000);
            let mut spent = BTreeSet::new();
            for event in &events {
                if event.meta.contains_key(meta::CONFERENCE_INVITE) {
                    assert_eq!(
                        event.meta[meta::CONFERENCE_ID],
                        serde_json::json!(rooms[0].id)
                    );
                    assert!(invitations.insert(grant.grant.committee.clone()));
                }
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
        if !invitations.is_empty() {
            assert_eq!(
                invitations,
                BTreeSet::from(["alpha".parse()?, "beta".parse()?])
            );
        }
        let counts = [
            items.len(),
            roots,
            rooms.len(),
            invitations.len(),
            answers,
            slots,
        ];
        println!("census {label} items roots rooms invites answers bound {counts:?}");
        assert_eq!(counts, expected, "{label}");
        if self.changes.last() != Some(&counts) {
            self.changes.push(counts);
        }
        assert_eq!(desk.dispatched().await?.len(), roots);
        self.audit_time += clock.elapsed();
        Ok(())
    }
}

async fn consume(
    desk: &dyn PersonalDesk,
    roots: &[DispatchReceipt],
) -> anyhow::Result<Vec<String>> {
    let mut evidence = vec![];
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
        evidence.push(format!(
            "{} #{} answer #{}",
            root.committee, root.root, reply.seq
        ));
        delivery.acknowledge().await?;
    }
    assert!(desk.replies(&[secretary()]).await?.is_empty());
    Ok(evidence)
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

const A: &str = "outside-a";
const B: &str = "outside-b";

fn outside(id: &str) -> SenatorName {
    agent::session_name(Runtime::Codex, id)
}
fn selector(id: &str) -> SessionSelector {
    SessionSelector {
        session_id: Some(id.to_owned()),
        claude_pid: None,
    }
}

// A live child stands in for each MCP helper. The test process is their
// common app-server. Neither helper is given access to a real profile.
fn helper() -> anyhow::Result<tokio::process::Child> {
    Ok(tokio::process::Command::new("/bin/cat")
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?)
}

fn connect(node: &Arc<Front>, link: &crate::daemon::node_mode::HubLink) -> watch::Sender<bool> {
    let (stop, shutdown) = watch::channel(false);
    let handler = Arc::new(crate::daemon::node_mode::FrontNode::new(
        node.clone(),
        "studio".into(),
    ));
    tokio::spawn(
        NodeConnector::new(link.client.clone(), handler)
            .with_status(link.connected.clone())
            .run(shutdown),
    );
    stop
}

async fn submit(node: &Front, peer: u32, id: &str, key: &str, text: &str) -> Reply {
    node.send_handover(
        Some(peer),
        selector(id),
        true,
        Goal {
            secretary: secretary(),
            key: key.into(),
            goal: text.into(),
        },
    )
    .await
}

fn result<T: serde::de::DeserializeOwned>(reply: Reply) -> T {
    assert!(reply.ok, "{:?}", reply.error);
    serde_json::from_value(reply.result.unwrap()).unwrap()
}

async fn review(
    daemon: &DaemonHandle,
    receipt: &HandoverReceipt,
    action: Decision,
) -> anyhow::Result<ReviewReceipt> {
    let req = Request::PersonalHandover {
        session: selector("secretary"),
        review: Review {
            committee: receipt.committee.clone(),
            thread: receipt.thread,
            digest: receipt.digest.clone(),
            action,
        },
    };
    Ok(ipc::request(daemon.socket(), &req, WAIT, WAIT).await?)
}

#[derive(Default)]
struct Metrics([usize; 5]);
impl Metrics {
    fn mark(&mut self, phase: &str) {
        let now = [
            LOCAL_CALLS.load(Ordering::Relaxed),
            NODE_CALLS.load(Ordering::Relaxed),
            NODE_API.load(Ordering::Relaxed),
            senate_keystore::keychain::read_count(),
            CHECKS.load(Ordering::Relaxed),
        ];
        if !phase.is_empty() {
            let [local, remote, api, reads, checks] = std::array::from_fn(|i| now[i] - self.0[i]);
            println!(
                "phase={phase} person_actions=0 local_ipc={local} node_rpc={remote} node_api={api} key_reads={reads} prompts=0 checks={checks}"
            );
        }
        self.0 = now;
    }
}

use std::sync::atomic::AtomicUsize;
static NODE_API: AtomicUsize = AtomicUsize::new(0);
pub(in crate::daemon) static CHECKS: AtomicUsize = AtomicUsize::new(0);
pub(in crate::daemon) static LOCAL_CALLS: AtomicUsize = AtomicUsize::new(0);
pub(in crate::daemon) static NODE_CALLS: AtomicUsize = AtomicUsize::new(0);

#[tokio::test]
#[ignore = "isolated acceptance run via scripts/acceptance/run.sh"]
async fn channel_rehearsal() -> anyhow::Result<()> {
    senate_keystore::keychain::use_fake();
    let mut times = vec![];
    let (elapsed, control) = Box::pin(scenario(false)).await?;
    times.push(elapsed.as_micros());
    for _ in 1..20 {
        let (elapsed, history) = Box::pin(scenario(false)).await?;
        assert_eq!(history, control);
        times.push(elapsed.as_micros());
    }
    times.sort();
    println!("control goal n=20 p50_us={} p95_us={}", times[9], times[18]);
    let (elapsed, history) = Box::pin(scenario(true)).await?;
    assert_eq!(history, control);
    println!(
        "faults goal_us={} matching control {control:?}",
        elapsed.as_micros()
    );
    Ok(())
}

async fn scenario(faults: bool) -> anyhow::Result<(Duration, Vec<Counts>)> {
    let mut history = History::default();
    println!("faults={faults}");
    let home = tempfile::tempdir()?;
    let url = format!("sqlite:{}", home.path().join("log.db").display());
    let store = senate_log::connect(&url).await?;
    let chairs = ["red", "green", "blue"].map(|s| s.parse::<SenatorName>().unwrap());
    let projects = ["alpha", "beta", "gamma"].map(|s| s.parse::<CommitteeId>().unwrap());
    let server = start(store.clone(), &chairs).await?;
    let dir = tempfile::tempdir()?;
    let (service, listener) = Service::for_test(&dir.path().join("remote")).await?;
    let listener = listener.into_std()?;
    let (hub, remote_task) = studio(dir, &server, service, &listener).await?;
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
    let mut presence = vec![];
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
        presence.push(shared.api.open_stream(project, Seq::ZERO, chair).await?);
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
    let laptop_home = tempfile::tempdir()?;
    let (_, client) = hub.device(
        "laptop",
        Scopes {
            node: true,
            ..Default::default()
        },
    );
    let transport = crate::remote::node_api::transport(client.clone());
    let mut laptop = test_front_with(
        laptop_home.path(),
        "laptop",
        Some(Arc::new(move |request| {
            NODE_API.fetch_add(1, Ordering::Relaxed);
            transport(request)
        })),
    )
    .await;
    let link = Arc::new(crate::daemon::node_mode::HubLink::new(
        "studio".into(),
        client,
    ));
    laptop.hub = Some(link.clone());
    let node = Arc::new(laptop);
    let mut source = helper()?;
    let mut other = helper()?;
    let intake: CommitteeId = "intake".parse()?;
    let owner = kernel_process::BoundProcess::capture(
        kernel_process::inspect(std::process::id())
            .unwrap()
            .identity,
    )
    .unwrap();
    let mut metrics = Metrics::default();
    metrics.mark("");
    for id in [A, B] {
        let store = &node.primary().store;
        store.upsert_session(&SessionUpsert {
            session_id: id.into(),
            cwd: laptop_home.path().into(),
            git_root: None,
            branch: None,
            inferred_committee: None,
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            ancestor_pids: vec![],
            runtime: Runtime::Codex,
            agent: outside(id),
            agent_source: AgentSource::Session,
        })?;
        store.claim_native_process(id, &owner, false)?;
    }
    metrics.mark("registration");
    for (id, peer) in [(A, source.id()), (B, other.id())] {
        let registered = node.primary().store.join_session(id, &intake)?;
        node.verify_session_instance(peer, &registered)?;
        admin
            .append(NewEvent::new(
                intake.clone(),
                Kind::Note,
                Address::senator(&outside(id)),
                "ready",
            ))
            .await?;
    }
    let mut stop = connect(&node, &link);
    hub.until("outside sessions", |h| {
        h.front.machines().sessions().1.len() == 2
    })
    .await;
    until_linked(&link, true).await;
    metrics.mark("binding");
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
    metrics.mark("appointment");
    let allowed = HandoverSource {
        machine: "laptop".into(),
        session: outside(A),
    };
    let (plan, table) = front
        .plan_personal(&lines, std::slice::from_ref(&allowed), "rehearsal")
        .await?;
    assert!(
        table.contains(&allowed.session.to_string()) && !table.contains(&outside(B).to_string())
    );
    let grants = front.issue_personal(plan).await?;
    assert_eq!(grants.len(), 3);
    let desk = shared.personal.as_ref().unwrap();
    assert_eq!(
        desk.confirmed(&grants[0].batch).await?.unwrap().sources,
        [allowed]
    );
    metrics.mark("confirmation");
    let start_time = std::time::Instant::now();
    let key = "goal-1";
    let goal = "Review three projects and follow up";
    let created: HandoverReceipt = result(submit(&node, source.id().unwrap(), A, key, goal).await);
    history.check("created", shared, &*store, [0; 6]).await?;
    if faults {
        let empty = [0; 6];
        let denied = submit(&node, other.id().unwrap(), B, key, goal)
            .await
            .error
            .unwrap();
        assert!(
            denied.message.contains("unauthorized handover"),
            "{denied:?}"
        );
        history
            .check("other-thread", shared, &*store, empty)
            .await?;
        let conflict = submit(&node, source.id().unwrap(), A, key, "changed")
            .await
            .error
            .unwrap();
        assert_eq!(conflict.code, "handover_conflict");
        history.check("conflict", shared, &*store, empty).await?;
        source.kill().await?;
        history.check("client-stop", shared, &*store, empty).await?;
        source = helper()?;
        let pid = source.id().unwrap();
        let (one, two) = tokio::join!(
            submit(&node, pid, A, key, goal),
            submit(&node, pid, A, key, goal)
        );
        for retry in [one, two] {
            assert_eq!(result::<HandoverReceipt>(retry), created);
        }
        history
            .check("before-accept", shared, &*store, empty)
            .await?;
    }
    let pending = desk.replies(&[secretary()]).await?;
    let [reminder] = pending.as_slice() else {
        bail!("expected one handover")
    };
    assert_eq!(reminder.handover_digest.as_ref(), Some(&created.digest));
    desk.claim_reply(reminder, Some(&"office".parse()?))
        .await?
        .unwrap()
        .acknowledge()
        .await?;
    let accepted = review(&daemon, &created, Decision::Accept).await?;
    history
        .check("accepted", shared, &*store, [1, 0, 0, 0, 0, 0])
        .await?;
    if faults {
        assert_eq!(
            result::<HandoverReceipt>(submit(&node, source.id().unwrap(), A, key, goal).await),
            created
        );
        assert_eq!(review(&daemon, &created, Decision::Accept).await?, accepted);
        history
            .check("after-accept", shared, &*store, [1, 0, 0, 0, 0, 0])
            .await?;
    }
    let item = accepted.item.unwrap();
    let selector = selector("secretary");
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
    let send = async |req: Request| {
        ipc::request::<serde_json::Value>(daemon.socket(), &req, WAIT, WAIT).await
    };
    let first = request(0, "review");
    if faults {
        drop(stop);
        hub.until("node offline", |h| !h.front.machines().online("laptop"))
            .await;
        let blocked = send(first.clone()).await.unwrap_err();
        assert!(blocked.to_string().contains("offline"), "{blocked:?}");
        history
            .check("node-offline", shared, &*store, [1, 0, 0, 0, 0, 0])
            .await?;
        stop = connect(&node, &link);
        hub.until("node back", |h| h.front.machines().online("laptop"))
            .await;
        drop(send(first.clone()).await?);
        history
            .check("lost-receipt", shared, &*store, [1, 1, 0, 0, 0, 1])
            .await?;
    }
    let receipt = |v: serde_json::Value| -> DispatchReceipt {
        assert_eq!(v["linked"], true);
        serde_json::from_value(v["receipt"].clone()).unwrap()
    };
    let root = if faults {
        let (a, b) = tokio::join!(send(first.clone()), send(first.clone()));
        let root = receipt(a?);
        assert_eq!(root, receipt(b?));
        assert!(root.replayed);
        history
            .check("concurrent", shared, &*store, [1, 1, 0, 0, 0, 1])
            .await?;
        assert_eq!(root, receipt(send(first.clone()).await?));
        history
            .check("repeat", shared, &*store, [1, 1, 0, 0, 0, 1])
            .await?;
        root
    } else {
        receipt(send(first).await?)
    };
    history
        .check("first", shared, &*store, [1, 1, 0, 0, 0, 1])
        .await?;
    let second = request(1, "review");
    let left = if faults {
        let (left, right) = tokio::join!(send(second.clone()), send(second));
        let (left, right) = (receipt(left?), receipt(right?));
        assert_eq!(left.event, right.event);
        assert_ne!(left.replayed, right.replayed);
        history
            .check("concurrent-new", shared, &*store, [1, 2, 0, 0, 0, 2])
            .await?;
        left
    } else {
        receipt(send(second).await?)
    };
    history
        .check("second", shared, &*store, [1, 2, 0, 0, 0, 2])
        .await?;
    let sent = vec![root, left, receipt(send(request(2, "review")).await?)];
    let seats = projects[..2]
        .iter()
        .map(|c| ConferenceSeatInput {
            target: Locator::on(c.clone(), Address::Chair),
        })
        .collect();
    let body = senate_core::CreateConferenceRequest {
        topic: "review".into(),
        seats,
        linked_threads: vec![],
        review: Default::default(),
        profile: None,
        from: None,
    };
    let convene =
        || shared.on_conference_convene(&selector, body.clone(), Some("review-1".parse().unwrap()));
    let keyed: KeyedConference = result(convene().await);
    assert_eq!(keyed.outcome, KeyedOutcome::Created);
    assert_eq!(keyed.delivery.len(), 2);
    assert!(
        keyed
            .delivery
            .iter()
            .all(|d| d.invite == InviteDelivery::Written),
        "{:?}",
        keyed.delivery
    );
    let room = keyed.summary;
    if faults {
        let replay: KeyedConference = result(convene().await);
        assert_eq!(replay.outcome, KeyedOutcome::Replayed);
        assert_eq!(replay.summary.id, room.id);
        history
            .check("room-replay", shared, &*store, [1, 3, 1, 2, 0, 3])
            .await?;
    }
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
    history
        .check("conference", shared, &*store, [1, 3, 1, 2, 0, 3])
        .await?;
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
    let mut references = consume(desk.as_ref(), &sent).await?;
    let repair = receipt(send(request(0, "repair finding")).await?);
    history
        .check("repair", shared, &*store, [1, 4, 1, 2, 3, 4])
        .await?;
    if faults {
        let err = send(request(0, "over quota")).await.unwrap_err();
        assert!(err.to_string().contains("used up"), "{err:?}");
        history
            .check("quota", shared, &*store, [1, 4, 1, 2, 3, 4])
            .await?;
        assert!(shared.store.begin_hibernation(&session, &host)?);
        shared.recover_hibernation()?;
        assert_eq!(
            shared.store.paused(&secretary())?.unwrap().phase,
            Some(crate::ipc::Hibernation::Hibernated)
        );
    }
    answer(&repair, 3).await?;
    let expected = [1, 4, 1, 2, 4, 4];
    drop(presence);
    let (server, hub, daemon, store, remote_task) = if faults {
        history.check("asleep", shared, &*store, expected).await?;
        drop(stop);
        hub.until("node disconnected", |h| {
            !h.front.machines().online("laptop")
        })
        .await;
        within(daemon.shutdown()).await;
        let Hub {
            dir,
            front,
            service,
            _stop,
        } = hub;
        drop((_stop, front));
        within(remote_task).await??;
        server.shutdown().await?;
        store.close().await?;
        let store = senate_log::connect(&url).await?;
        let server = start(store.clone(), &chairs).await?;
        let (hub, remote_task) = studio(dir, &server, service, &listener).await?;
        let daemon = serve_local(hub.front.clone())?;
        stop = connect(&node, &link);
        hub.until("reconnected", |h| h.front.machines().online("laptop"))
            .await;
        until_linked(&link, true).await;
        let shared = hub.front.primary();
        history.check("restart", shared, &*store, expected).await?;
        let paused = shared.store.paused(&secretary())?.unwrap();
        assert_eq!(paused.phase, Some(crate::ipc::Hibernation::Hibernated));
        assert!(shared.store.transition_sleep(&paused, None)?);
        host_secretary(shared)?;
        (server, hub, daemon, store, remote_task)
    } else {
        (server, hub, daemon, store, remote_task)
    };
    let shared = hub.front.primary();
    references.extend(
        consume(
            shared.personal.as_ref().unwrap().as_ref(),
            std::slice::from_ref(&repair),
        )
        .await?,
    );
    let evidence = format!("{} · {}", room.id, references.join(", "));
    let report = Decision::Report {
        id: EventId::new(),
        progress: Progress::Answered,
        text: evidence.clone(),
    };
    let reported = review(&daemon, &created, report.clone()).await?;
    assert_eq!(reported.item, Some(item));
    if faults {
        assert_eq!(review(&daemon, &created, report).await?, reported);
    }
    let thread = node
        .primary()
        .on_thread(
            &SessionSelector {
                session_id: Some(A.into()),
                claude_pid: None,
            },
            Some(intake.clone()),
            created.thread,
            false,
        )
        .await?;
    let elapsed = start_time.elapsed() - history.audit_time;
    assert_eq!(
        thread
            .events
            .iter()
            .filter(|e| e.meta.contains_key(handover::ROOT))
            .count(),
        1
    );
    let mut expected_states = vec![HandoverState::Delivered, HandoverState::Accepted];
    expected_states.extend(
        sent.iter()
            .chain([&repair])
            .map(|r| HandoverState::Dispatched {
                committee: r.committee.clone(),
                thread: r.root,
            }),
    );
    expected_states.push(HandoverState::Report {
        progress: Progress::Answered,
    });
    let mut states = vec![];
    for event in &thread.events {
        if let Some(raw) = event.meta.get(handover::STATUS) {
            let status: HandoverStatus = serde_json::from_value(raw.clone())?;
            assert_eq!(status.root, created.event);
            assert_eq!(event.to, [Address::senator(&outside(A))]);
            if matches!(status.state, HandoverState::Report { .. }) {
                assert_eq!(event.seq, reported.answer);
                assert_eq!(event.body, evidence);
            }
            states.push(status.state);
        }
    }
    assert_eq!(states, expected_states);
    println!(
        "source #{} states {states:?} evidence {evidence}",
        created.thread
    );
    metrics.mark("later-goal");
    history.check("answered", shared, &*store, expected).await?;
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
    let lines = hub.front.personal(ipc::PersonalRequest::View).await?;
    assert_eq!(lines.len(), 3);
    assert!(
        lines
            .iter()
            .all(|g| matches!(g.line, senate_core::personal::LineState::Revoked { .. }))
    );
    history.check("revoked", shared, &*store, expected).await?;
    let refused = submit(&node, source.id().unwrap(), A, "fresh", "after revoke")
        .await
        .error
        .unwrap();
    assert!(
        refused.message.contains("unauthorized handover"),
        "{refused:?}"
    );
    history
        .check("revoked-source", shared, &*store, expected)
        .await?;
    metrics.mark("cleanup");
    source.kill().await?;
    other.kill().await?;
    drop(stop);
    within(daemon.shutdown()).await;
    drop(hub);
    within(remote_task).await??;
    server.shutdown().await?;
    Ok((elapsed, history.changes))
}
