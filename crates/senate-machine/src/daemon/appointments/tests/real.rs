//! Real local desk, SINS committee writers, and isolated device transports.
use super::*;
use crate::daemon::appointed_tests::{check_presence, rig, rig_counted, rig_under};
use senate_core::CommitteeSeatAction;
use senate_log::MemoryStore;

async fn start(
    home: &std::path::Path,
    store: Arc<MemoryStore>,
    speaker: &str,
) -> (senate_server::Running, Front) {
    let (server, front) = rig_counted(home, store, Arc::default(), speaker, false).await;
    server
        .admin()
        .unwrap()
        .set_appointed_authority(true)
        .await
        .unwrap();
    front.primary().verified_me().await.unwrap();
    assert!(front.primary().appointments_enabled());
    (server, front)
}

fn request(role: Role, cs: &[&str]) -> Action {
    Action::Request {
        role,
        committees: names(cs),
        note: None,
    }
}
fn approve(card: &Card) -> Decision {
    Decision::Approve {
        id: card.id.clone(),
    }
}
fn read(reply: Reply) -> Card {
    assert!(reply.ok, "{:?}", reply.error);
    serde_json::from_value::<Vec<Card>>(reply.result.unwrap())
        .unwrap()
        .remove(0)
}
async fn device(front: &Arc<Front>, origin: &'static str, decision: Decision) -> Card {
    read(
        approval_guard::VERIFIED_ORIGIN
            .scope(
                origin,
                front.dispatch_authorized(Request::AppointmentDesk { decision }),
            )
            .await,
    )
}
async fn device_error(front: &Arc<Front>, decision: Decision) -> String {
    approval_guard::VERIFIED_ORIGIN
        .scope(
            "person-terminal",
            front.dispatch_authorized(Request::AppointmentDesk { decision }),
        )
        .await
        .error
        .unwrap()
        .message
}
async fn heartbeat(s: &Shared, cs: &[&str]) {
    worker_presence(s, cs, false).await
}
async fn worker_presence(s: &Shared, cs: &[&str], left: bool) {
    for c in names(cs) {
        s.api
            .heartbeat(
                &c,
                &senate_core::api::Heartbeat {
                    dir: None,
                    branch: None,
                    hosted: None,
                    paused: false,
                    agent: "worker".parse().unwrap(),
                    sessions: u32::from(!left),
                    cursor: Seq::ZERO,
                    left,
                },
            )
            .await
            .unwrap();
    }
}
async fn seat(s: &Shared, c: &str, action: CommitteeSeatAction) {
    s.api
        .set_committee_seat(
            &c.parse().unwrap(),
            &senate_core::api::SetCommitteeSeat {
                senator: "worker".parse().unwrap(),
                action,
                id: EventId::new(),
                acted_by: None,
                duty: None,
                keep_alias: false,
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn off_then_mac_and_terminal_replace_only_the_displayed_chair() {
    let dir = tempfile::tempdir().unwrap();
    let (server, mut front) = rig(dir.path(), Arc::new(MemoryStore::new())).await;
    let s = front.primary().clone();
    let worker = session(&s, "run", "worker");
    let chair = || request(Role::Chair, &["studio"]);
    assert_eq!(
        s.appointment_call(worker.clone(), chair())
            .await
            .error
            .unwrap()
            .code,
        ipc::APPOINTMENTS_OFF
    );
    assert!(!s.store.has_appointment_table());
    for _ in 0..2 {
        let reply = front
            .person_appointment(Decision::Overview, false, s.machines.local())
            .await;
        let view: ipc::AppointmentOverview = serde_json::from_value(reply.result.unwrap()).unwrap();
        assert!(view.local && !view.enabled);
        assert!(s.on_status().unwrap().appointment_review);
    }
    let review = front
        .person_appointment(Decision::ReviewRules, false, "laptop")
        .await;
    assert_eq!(
        review.result.unwrap(),
        serde_json::to_value(front.chair_review().await.unwrap()).unwrap()
    );
    assert!(!s.store.has_appointment_table());
    crate::daemon::appointed_tests::enable(&front).await;
    front.user_presence_auth = false;
    let front = Arc::new(front);
    let c = one(&s, &worker, chair()).await;
    assert!(!s.on_status().unwrap().appointment_review);
    let won = device(&front, "person-terminal", approve(&c)).await;
    assert_eq!(won.state, State::Applied);
    check_presence(&s, &"studio".parse().unwrap(), false)
        .await
        .unwrap();
    let next = session(&s, "next", "next");
    let replacement = one(&s, &next, chair()).await;
    assert!(replacement.question.contains("replaces worker"));
    let other = session(&s, "lead", "lead");
    let stale = one(&s, &other, chair()).await;
    let replaced = device(&front, "app", approve(&replacement)).await;
    assert_eq!(replaced.state, State::Applied);
    let changed = device(&front, "app", approve(&stale)).await;
    assert_eq!(changed.state, State::Superseded);
    assert_eq!(changed.question, stale.question);
    assert!(changed.chair_now.unwrap().contains("next"));
    assert!(changed.reason.is_some());
    let info = s
        .verified_chair_info(&"studio".parse().unwrap())
        .await
        .unwrap();
    assert_eq!(info.appointment().unwrap().id, replacement.id);
    assert_eq!(info.appointments.len(), 2);
    server.shutdown().await.unwrap();
}

async fn name_chair(
    s: &Arc<Shared>,
    who: &Caller,
    committee: &str,
    senator: &str,
) -> Result<senate_core::api::ChairInfo, IpcError> {
    let action = Action::Chair {
        id: EventId::new(),
        committee: committee.parse().unwrap(),
        senator: senator.parse().unwrap(),
    };
    let reply = s.appointment_call(who.clone(), action).await;
    match reply.error {
        Some(error) => Err(error),
        None => Ok(serde_json::from_value(reply.result.unwrap()).unwrap()),
    }
}

#[tokio::test]
async fn a_secretary_appoints_chairs_only_where_it_is_appointed() {
    let dir = tempfile::tempdir().unwrap();
    let (server, mut front) = start(dir.path(), Arc::new(MemoryStore::new()), "alice").await;
    front.user_presence_auth = false;
    let front = Arc::new(front);
    let s = front.primary();
    heartbeat(s, &["api", "web"]).await;
    let secretary = session(s, "run", "worker");
    let other = session(s, "other", "lead");

    // Nobody's secretary yet, so nobody appoints.
    assert!(name_chair(s, &secretary, "api", "lead").await.is_err());
    let card = one(s, &secretary, request(Role::Secretary, &["api"])).await;
    let done = device(&front, "app", approve(&card)).await;
    assert_eq!(done.state, State::Applied);

    for (who, committee, chair, why) in [
        (&secretary, "web", "lead", "a committee it does not manage"),
        (&secretary, "api", "worker", "itself"),
        (&other, "api", "next", "not a secretary"),
        (&other, "api", "lead", "not a secretary, naming itself"),
    ] {
        let refused = name_chair(s, who, committee, chair).await;
        assert!(refused.is_err(), "{why}: {refused:?}");
        let info = s
            .verified_chair_info(&committee.parse().unwrap())
            .await
            .unwrap();
        assert!(info.appointment().is_none(), "{why}: {info:?}");
    }

    let first = name_chair(s, &secretary, "api", "lead").await.unwrap();
    let term = first.appointment().unwrap().clone();
    assert!(matches!(
        &term.basis,
        senate_core::AppointmentBasis::Secretary { secretary, appointment }
            if secretary == &"worker".parse::<SenatorName>().unwrap() && appointment == &card.id
    ));
    // Repeating it keeps the term, and with it the work under way.
    let again = name_chair(s, &secretary, "api", "lead").await.unwrap();
    assert_eq!(again.appointment().unwrap().id, term.id);
    // Being chair does not let it name the next one.
    assert!(name_chair(s, &other, "api", "next").await.is_err());
    // Replacing the chair ends the first term.
    let next = name_chair(s, &secretary, "api", "next").await.unwrap();
    assert_ne!(next.appointment().unwrap().id, term.id);

    // Once removed, it appoints nobody, not even when the removal lands
    // after its appointment was checked. The chair it named stays.
    let review = Decision::ReviewRemoval {
        senator: "worker".parse().unwrap(),
        committee: None,
    };
    let removal = device(&front, "app", review).await;
    let removed = device(&front, "app", approve(&removal)).await;
    assert_eq!(removed.state, State::Applied);
    assert!(name_chair(s, &secretary, "api", "lead").await.is_err());
    let api: CommitteeId = "api".parse().unwrap();
    let checked = s.verified_chair_info(&api).await.unwrap().state();
    let raced = s
        .appoint_confirmed(
            EventId::new(),
            &api,
            &"lead".parse().unwrap(),
            checked,
            ChairDecision::Session("worker".parse().unwrap()),
        )
        .await;
    assert!(raced.is_err());
    let left = s
        .verified_chair_info(&"api".parse().unwrap())
        .await
        .unwrap();
    assert_eq!(
        left.appointment().unwrap().chair,
        "next".parse::<SenatorName>().unwrap()
    );
    server.shutdown().await.unwrap();
}

/// The way every session comes in: the calling process has to own the
/// session it names, and a managed seat is refused under any name.
#[cfg(unix)]
#[tokio::test]
async fn only_the_secretarys_own_process_appoints_a_chair() -> anyhow::Result<()> {
    use crate::kernel_process::{BoundProcess, inspect};
    let dir = tempfile::tempdir()?;
    let (server, mut front) = start(dir.path(), Arc::new(MemoryStore::new()), "alice").await;
    front.user_presence_auth = false;
    let front = Arc::new(front);
    let s = front.primary();
    heartbeat(s, &["api"]).await;
    let secretary = session(s, "run", "worker");
    session(s, "boss", "lead");
    let card = one(s, &secretary, request(Role::Secretary, &["api"])).await;
    let done = device(&front, "app", approve(&card)).await;
    assert_eq!(done.state, State::Applied);

    let program = || {
        tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
    };
    let (own, chair, managed) = (program()?, program()?, program()?);
    let [own, chair, managed] = [&own, &chair, &managed].map(|p| p.id().unwrap());
    for (id, pid) in [("run", own), ("boss", chair)] {
        let owner = BoundProcess::capture(inspect(pid)?.identity)?;
        s.store.claim_native_process(id, &owner, false)?;
    }
    let seat = format!("{}test", crate::daemon::managed_acp::SESSION_PREFIX);
    let _seat = s.managed_acp.register(
        seat.clone(),
        "worker".parse()?,
        "api".parse()?,
        dir.path().into(),
        managed,
    )?;

    let call = async |peer: Option<u32>, id: Option<&str>, senator: &str| {
        let selector = SessionSelector {
            session_id: id.map(Into::into),
            claude_pid: None,
        };
        let action = Action::Chair {
            id: EventId::new(),
            committee: "api".parse().unwrap(),
            senator: senator.parse().unwrap(),
        };
        front.appointment_session(peer, selector, action).await
    };
    let test = std::process::id();
    for (peer, id, why) in [
        (
            Some(chair),
            Some("run"),
            "a chair naming the secretary's session",
        ),
        (Some(managed), Some("run"), "a managed seat naming it"),
        (Some(test), Some("run"), "a program with no session"),
        (None, Some("run"), "an unknown caller"),
        (Some(own), None, "no session named"),
        (Some(chair), Some("boss"), "a chair as itself"),
        (
            Some(managed),
            Some(seat.as_str()),
            "a managed seat as itself",
        ),
    ] {
        let reply = call(peer, id, "next").await;
        assert!(!reply.ok, "{why}");
        let info = s.verified_chair_info(&"api".parse()?).await?;
        assert!(info.appointments.is_empty(), "{why}: {info:?}");
    }
    let reply = call(Some(own), Some("run"), "lead").await;
    assert!(reply.ok, "{:?}", reply.error);
    // An appointed chair is still not the committee's secretary.
    assert!(!call(Some(chair), Some("boss"), "next").await.ok);
    server.shutdown().await?;
    Ok(())
}

/// What the model is for: a session asks for three committees at once and the
/// person confirms once. The secretary then appoints chairs and hands them
/// goals, and each chair starts a worker and gives it more work. Nothing in
/// between waits for the person.
#[cfg(unix)]
#[tokio::test]
async fn one_confirmation_carries_three_committees_to_the_follow_up_work() -> anyhow::Result<()> {
    let dir = crate::testenv::short_tempdir()?;
    let (server, mut front) = start(dir.path(), Arc::new(MemoryStore::new()), "alice").await;
    front.user_presence_auth = false;
    let front = Arc::new(front);
    let s = front.primary();
    let all = ["api", "studio", "web"];
    heartbeat(s, &all).await;
    let secretary = session(s, "run", "worker");
    s.store.join_session("run", &"studio".parse()?)?;
    let by = |id: &str| SessionSelector {
        session_id: Some(id.into()),
        claude_pid: None,
    };

    let card = one(s, &secretary, request(Role::Secretary, &all)).await;
    let confirmed = device(&front, "app", approve(&card)).await;
    assert_eq!(confirmed.state, State::Applied, "{confirmed:?}");
    assert_eq!(confirmed.completed, names(&all));

    let mut input = crate::daemon::appointed_tests::first_task_input(dir.path())?;
    for (name, chair) in [("api", "lead"), ("studio", "lead"), ("web", "next")] {
        let c: CommitteeId = name.parse()?;
        let who: SenatorName = chair.parse()?;
        let seat = format!("{chair}-{name}");
        session(s, &seat, chair);
        s.store.join_session(&seat, &c)?;
        s.api
            .heartbeat(
                &c,
                &senate_core::api::Heartbeat {
                    dir: None,
                    branch: None,
                    hosted: None,
                    paused: false,
                    agent: who.clone(),
                    sessions: 1,
                    cursor: Seq::ZERO,
                    left: false,
                },
            )
            .await?;
        // The secretary appoints the chair, in its own name.
        let info = name_chair(s, &secretary, name, chair).await?;
        let term = info.appointment().expect("an appointed chair").clone();
        assert_eq!(term.by, "worker".parse::<SenatorName>()?);

        // It hands over the goal, and the chair takes it.
        let sent = Box::pin(s.on_send(
            &by("run"),
            crate::daemon::roles::SendMessage {
                kind: ipc::SayKind::Request,
                to: vec![],
                at: Some(format!("{name}::chair").parse()?),
                body: format!("goal for {name}"),
                refs: None,
                id: Some(ipc::MessageId::new_work(Some(name.into()), None)),
            },
        ))
        .await?;
        assert!(!sent.on_the_desk(), "{name}: the goal waits for the person");
        let goal = s.on_inbox(&by(&seat), None, None, true).await?.handoffs;
        assert_eq!(goal.len(), 1, "{name}: {goal:?}");
        Box::pin(s.on_chair_handoff(&by(&seat), goal[0].0, None)).await?;

        // The chair starts a worker with a first task and adds two more.
        input.committee = c.clone();
        input.prompt = Some(format!("first task for {name}"));
        let caller = ipc::RemoteSpawnCaller::Session {
            senator: who.clone(),
            committee: Some(c.clone()),
            managed_acp: false,
        };
        let started = Box::pin(s.on_spawn_attempt(
            &by(&seat),
            Some(&caller),
            input.clone(),
            &ipc::new_spawn_attempt_id(),
        ))
        .await?;
        let mut work = vec![started.request.expect("the first task was sent")];
        for body in ["second", "third"] {
            let more = crate::daemon::committee_ops::AskMessage {
                to: vec![Address::senator(&started.senator)],
                body: format!("{body} task for {name}"),
                refs: None,
                id: None,
                request: true,
                thread: started.request,
            };
            work.push(Box::pin(s.on_ask(&by(&seat), more)).await?.seq);
        }
        for (seq, task) in work.into_iter().zip(["first", "second", "third"]) {
            let event = s.fetch_event(&c, seq).await?;
            assert!(
                event.body.contains(&format!("{task} task for {name}")),
                "{event:?}"
            );
            assert_eq!(event.from, Address::senator(&who));
            assert_eq!(
                senate_core::delegation::grant_id(&event),
                Some(term.id.clone())
            );
            let permit = s.api.delegation(&c, seq).await?.expect("a live permit");
            assert!(
                permit.allows(
                    &event,
                    &started.senator,
                    &s.config.person,
                    chrono::Utc::now()
                ),
                "{name}: task {seq} waits for the person"
            );
        }
    }

    // The one thing the person ever decided is that confirmation, by the
    // whole journal, settled cards included.
    let [settled] = &s.store.all_appointments()?[..] else {
        panic!("one card, and one only");
    };
    assert_eq!(settled.card.id, card.id);
    assert_eq!(settled.card.state, State::Applied);
    assert!(matches!(
        &settled.card.decided_by,
        Some(ipc::AppointmentActor::Person { speaker, .. })
            if speaker == &"alice".parse::<SenatorName>()?
    ));
    for c in names(&all) {
        let page = s.api.events(&c, Seq::ZERO, None).await?;
        assert!(!page.has_more, "{c}: only part of the log was read");
        // Every trace of the person, as the author or inside a record.
        let traces: Vec<_> = page
            .events
            .iter()
            .filter(|event| event.to_string().contains("alice"))
            .collect();
        assert_eq!(traces.len(), 1, "{c}: the person acted again: {traces:#?}");
        assert!(
            traces[0].to_string().contains(&card.id.to_string()),
            "{c}: not the confirmed appointment: {:#}",
            traces[0]
        );
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn real_scope_resumes_partial_writes_and_only_speaker_removes() {
    let dir = tempfile::tempdir().unwrap();
    let (server, mut front) = start(dir.path(), Arc::new(MemoryStore::new()), "alice").await;
    front.user_presence_auth = false;
    let front = Arc::new(front);
    let s = front.primary();
    heartbeat(s, &["alpha", "middle", "zeta"]).await;
    let worker = session(s, "run", "worker");
    let scope = |cs: &[&str]| request(Role::Secretary, cs);
    seat(s, "middle", CommitteeSeatAction::Unseat).await;
    let c = one(s, &worker, scope(&["alpha", "middle", "zeta"])).await;
    let partial = device(&front, "app", approve(&c)).await;
    assert_eq!(partial.state, State::Approved, "{partial:?}");
    assert_eq!(partial.pending, names(&["middle"]));
    assert_eq!(partial.completed, names(&["alpha", "zeta"]));
    seat(s, "middle", CommitteeSeatAction::Join).await;
    let result = device(&front, "person-terminal", approve(&c)).await;
    assert_eq!(result.state, State::Applied);
    assert_eq!(result.completed, c.committees);
    assert_eq!(result.decided_by, partial.decided_by);
    let more = one(s, &worker, scope(&["studio"])).await;
    assert_eq!(more.committees, names(&["studio"]));
    assert_eq!(more.retained, c.committees);
    assert!(
        more.question
            .contains("Already manages alpha, middle, zeta.")
    );
    assert_eq!(
        device(&front, "app", approve(&more)).await.state,
        State::Applied
    );
    assert!(
        !s.appointment_call(worker.clone(), scope(&["studio"]))
            .await
            .ok
    );
    let who = "worker".parse::<SenatorName>().unwrap();
    for name in ["studio", "alpha", "middle", "zeta"] {
        let info = s.verified_chair_info(&name.parse().unwrap()).await.unwrap();
        let held = info.secretary(&who).unwrap();
        assert_eq!(&held.id, if name == "studio" { &more.id } else { &c.id });
        assert!(held.unverified);
        assert_eq!(info.secretaries.len(), 1);
    }
    let review = |committee| Decision::ReviewRemoval {
        senator: who.clone(),
        committee,
    };
    assert!(
        !s.appointment_call(
            worker,
            Action::Desk {
                decision: review(None)
            }
        )
        .await
        .ok
    );
    let stale = device(&front, "app", review(None)).await;
    let single = device(&front, "app", review(Some("alpha".parse().unwrap()))).await;
    assert!(single.removal);
    assert_eq!(single.retained, names(&["middle", "studio", "zeta"]));
    assert_eq!(
        device(&front, "person-terminal", approve(&single))
            .await
            .state,
        State::Applied
    );
    assert_eq!(
        device(&front, "app", approve(&stale)).await.state,
        State::Superseded
    );
    let all = device(&front, "app", review(None)).await;
    assert!(all.retained.is_empty());
    assert_eq!(all.committees, single.retained);
    assert_eq!(
        device(&front, "app", approve(&all)).await.state,
        State::Applied
    );
    let scopes = s
        .personal
        .as_ref()
        .unwrap()
        .list_secretary_scopes(None)
        .await
        .unwrap();
    assert!(scopes.iter().all(|scope| scope.committees.is_empty()));
    server.shutdown().await.unwrap();
}

/// Under a parent the Speaker is written as the parent's senator
/// (`/acme::senator::alice`). It is still the person whose machine this is.
#[tokio::test]
async fn a_person_seated_in_the_parent_senate_decides_appointments() {
    let dir = tempfile::tempdir().unwrap();
    let (server, mut front) = rig_under(
        dir.path(),
        Arc::new(MemoryStore::new()),
        Arc::default(),
        "alice",
        false,
        Some("/acme"),
    )
    .await;
    server
        .admin()
        .unwrap()
        .set_appointed_authority(true)
        .await
        .unwrap();
    front.user_presence_auth = false;
    let front = Arc::new(front);
    let s = front.primary();
    let me = s.verified_me().await.unwrap();
    assert!(me.office.unwrap().speaker_here().is_none());
    heartbeat(s, &["alpha", "middle"]).await;
    let worker = session(s, "run", "worker");

    let asked = request(Role::Secretary, &["alpha", "middle"]);
    let card = one(s, &worker, asked).await;
    assert_eq!(card.committees, names(&["alpha", "middle"]));
    assert_eq!(
        device(&front, "person-terminal", Decision::List).await.id,
        card.id
    );
    // The session that asked cannot decide, and it is told why.
    let refused = s
        .appointment_call(worker.clone(), answer(&card, true))
        .await
        .error
        .unwrap();
    assert_eq!(refused.code, codes::NOT_PRESIDING);
    assert!(
        refused.message.contains("a terminal outside any agent"),
        "{refused:?}"
    );
    let missing = device_error(&front, Decision::Show { id: EventId::new() }).await;
    assert!(missing.contains("no such appointment request"), "{missing}");
    let done = device(&front, "person-terminal", approve(&card)).await;
    assert_eq!(done.state, State::Applied, "{done:?}");
    assert!(matches!(done.decided_by, Some(Actor::Person { .. })));
    let who = "worker".parse::<SenatorName>().unwrap();
    for (name, held) in [("alpha", true), ("middle", true), ("studio", false)] {
        let info = s.verified_chair_info(&name.parse().unwrap()).await.unwrap();
        assert_eq!(info.secretary(&who).is_some(), held, "{name}");
    }

    let chair = one(s, &worker, request(Role::Chair, &["studio"])).await;
    let done = device(&front, "app", approve(&chair)).await;
    assert_eq!(done.state, State::Applied, "{done:?}");
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn agent_speaker_is_the_recorded_writer_for_both_roles() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = start(dir.path(), Arc::new(MemoryStore::new()), "next").await;
    let s = front.primary();
    let worker = session(s, "run", "worker");
    let ai = session(s, "judge", "next");
    for role in [Role::Secretary, Role::Chair] {
        let card = one(s, &worker, request(role, &["studio"])).await;
        assert!(
            !s.appointment_call(local_person(true), answer(&card, true))
                .await
                .ok
        );
        let result = one(s, &ai, answer(&card, true)).await;
        assert_eq!(result.state, State::Applied, "{result:?}");
        assert!(matches!(result.decided_by, Some(Actor::Session { .. })));
    }
    let info = s
        .verified_chair_info(&"studio".parse().unwrap())
        .await
        .unwrap();
    assert!(matches!(
        info.appointment().unwrap().basis,
        senate_core::AppointmentBasis::Speaker {
            session: true,
            unverified: false,
            ..
        }
    ));
    let held = info.secretary(&"worker".parse().unwrap()).unwrap();
    assert_eq!(held.by.to_string(), "next");
    assert!(!held.unverified);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn paired_app_and_mac_race_with_one_real_appointment() {
    use crate::remote::{AppSession, Client, Scopes, Service};
    let dir = tempfile::tempdir().unwrap();
    let (server, mut front) = start(dir.path(), Arc::new(MemoryStore::new()), "alice").await;
    front.user_presence_auth = true;
    let front = Arc::new(front);
    let s = front.primary();
    let (service, listener) = Service::for_test(&dir.path().join("phone-link"))
        .await
        .unwrap();
    let (_, credentials) = service
        .grant_for_test(
            "iphone",
            Scopes {
                app_read: true,
                app_control: true,
                app_speaker: true,
                ..Default::default()
            },
        )
        .unwrap();
    let phone = AppSession::new(Client::from_credentials(&credentials).unwrap());
    let (_stop, shutdown) = tokio::sync::watch::channel(false);
    tokio::spawn(service.serve(listener, front.clone(), shutdown));
    let timeout = Duration::from_secs(10);
    let review = phone
        .call(
            &Request::AppointmentDesk {
                decision: Decision::ReviewRules,
            },
            false,
            timeout,
        )
        .await
        .unwrap();
    let reviewed: ipc::ChairReview = serde_json::from_value(review.result.unwrap()).unwrap();
    assert_eq!(reviewed, front.chair_review().await.unwrap());
    let attempt = phone
        .call(
            &Request::Personal(ipc::PersonalRequest::EnableChairs { reviewed }),
            true,
            timeout,
        )
        .await;
    assert!(!attempt.is_ok_and(|reply| reply.ok));
    let worker = session(s, "run", "worker");
    let c = one(s, &worker, request(Role::Chair, &["studio"])).await;
    let req = Request::AppointmentDesk {
        decision: approve(&c),
    };
    let (a, b) = tokio::join!(
        device(&front, "app", approve(&c)),
        phone.call(&req, true, Duration::from_secs(10))
    );
    assert_eq!(a, read(b.unwrap()));
    assert_eq!(a.state, State::Applied);
    let info = s
        .verified_chair_info(&"studio".parse().unwrap())
        .await
        .unwrap();
    assert_eq!(info.appointments.len(), 1);
    assert_eq!(info.appointment().unwrap().id, c.id);
    let c = one(s, &worker, request(Role::Secretary, &["studio"])).await;
    let req = Request::AppointmentDesk {
        decision: approve(&c),
    };
    let result = read(
        phone
            .call(&req, true, Duration::from_secs(10))
            .await
            .unwrap(),
    );
    assert_eq!(result.state, State::Applied);
    assert!(
        matches!(result.decided_by,Some(Actor::Person{machine:Some(m),presence_checked:true,..}) if m=="iphone")
    );
    let reply = phone
        .call(
            &Request::AppointmentDesk {
                decision: Decision::Overview,
            },
            false,
            timeout,
        )
        .await
        .unwrap();
    let view: ipc::AppointmentOverview = serde_json::from_value(reply.result.unwrap()).unwrap();
    assert!(view.presence_required && !view.local && view.enabled);
    assert_eq!(view.scopes[0].committees, names(&["studio"]));
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_at_the_decision_boundary_rechecks_speaker_and_recovers_the_same_id() {
    for speaker in ["next", "alice"] {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(MemoryStore::new());
        let (server, front) = start(dir.path(), log.clone(), "alice").await;
        let s = front.primary();
        let worker = session(s, "run", "worker");
        let card = one(s, &worker, request(Role::Chair, &["studio"])).await;
        let committee = &card.committees[0];
        {
            // Stop the writer precisely after the durable decision, before SINS.
            let _hold = s.chair_change(committee).await;
            let mut events = s.watch.subscribe();
            tokio::select! {
                result = s.handle_appointment(local_person(false), answer(&card,true)) => panic!("{result:?}"),
                () = async {
                    while s.record(&card.id).unwrap().card.state != State::Approved {
                        events.recv().await.unwrap();
                    }
                } => {}
            }
        }
        let approved = s.record(&card.id).unwrap();
        drop(front);
        server.shutdown().await.unwrap();
        let (server, front) = start(dir.path(), log, speaker).await;
        let s = front.primary();
        session(s, "run", "worker");
        s.recover_appointments().await.unwrap();
        let result = s.record(&card.id).unwrap().card;
        let info = s.verified_chair_info(committee).await.unwrap();
        if speaker == "next" {
            assert_eq!(result.state, State::GrantRefused);
            assert!(info.appointments.is_empty());
        } else {
            assert_eq!(result.state, State::Applied);
            assert_eq!(info.appointment().unwrap().id, card.id);
            check_presence(s, committee, false).await.unwrap();
            // A reply lost before local acknowledgement, then a removal.
            seat(s, "studio", CommitteeSeatAction::Unseat).await;
            s.save_card(&approved).unwrap();
            s.recover_appointments().await.unwrap();
            let info = s.verified_chair_info(committee).await.unwrap();
            assert!(info.appointment().is_none());
            assert_eq!(info.appointments.len(), 1);
            assert_eq!(s.record(&card.id).unwrap().card.state, State::Applied);
        }
        server.shutdown().await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn cli_local_ipc_confirms_removal_with_presence_disabled() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, mut front) = start(dir.path(), Arc::new(MemoryStore::new()), "alice").await;
    front.user_presence_auth = false;
    let front = Arc::new(front);
    let s = front.primary();
    let worker = session(s, "run", "worker");
    let card = one(s, &worker, request(Role::Secretary, &["studio"])).await;
    let (_tx, rx) = tokio::sync::watch::channel(false);
    let (client, daemon) = crate::local::Stream::pair()?;
    let run = tokio::spawn(crate::daemon::dispatch::serve_connection(
        front.clone(),
        daemon,
        rx,
    ));
    let mut client = ipc::IpcClient::from_stream(&dir.path().join("fixture"), client);
    let mut send = async |decision| -> anyhow::Result<Card> {
        let mut cards: Vec<Card> = client
            .call(
                &Request::AppointmentDesk { decision },
                Duration::from_secs(5),
            )
            .await?;
        Ok(cards.remove(0))
    };
    assert_eq!(send(approve(&card)).await?.state, State::Applied);
    let removal = send(Decision::ReviewRemoval {
        senator: card.senator,
        committee: None,
    })
    .await?;
    let done = send(approve(&removal)).await?;
    assert_eq!(done.state, State::Applied);
    assert!(matches!(
        done.decided_by,
        Some(Actor::Person {
            presence_checked: false,
            ..
        })
    ));
    drop(client);
    run.await?;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn removing_a_partial_scope_stops_recovery_of_the_old_operation() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = start(dir.path(), Arc::new(MemoryStore::new()), "alice").await;
    let s = front.primary();
    heartbeat(s, &["middle"]).await;
    seat(s, "middle", CommitteeSeatAction::Unseat).await;
    let worker = session(s, "run", "worker");
    let c = one(s, &worker, request(Role::Secretary, &["studio", "middle"])).await;
    let speaker = local_person(true);
    let partial = one(s, &speaker, answer(&c, true)).await;
    assert_eq!(partial.pending, names(&["middle"]));
    let remove = one(
        s,
        &speaker,
        Action::Desk {
            decision: Decision::ReviewRemoval {
                senator: c.senator.clone(),
                committee: None,
            },
        },
    )
    .await;
    assert_eq!(remove.committees, c.committees);
    assert!(remove.question.contains("pending changes for middle"));
    assert_eq!(
        one(s, &speaker, answer(&remove, true)).await.state,
        State::Applied
    );
    seat(s, "middle", CommitteeSeatAction::Join).await;
    s.recover_appointments().await.unwrap();
    assert_eq!(
        one(s, &speaker, answer(&c, true)).await.state,
        State::Superseded
    );
    for name in c.committees {
        assert!(
            s.verified_chair_info(&name)
                .await
                .unwrap()
                .secretary(&c.senator)
                .is_none()
        );
    }
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn additions_keep_private_scope_and_explicitly_end_archived_appointments() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = start(dir.path(), Arc::new(MemoryStore::new()), "alice").await;
    let s = front.primary();
    heartbeat(s, &["old", "hidden"]).await;
    let worker = session(s, "run", "worker");
    let person = local_person(true);
    let c = one(s, &worker, request(Role::Secretary, &["old", "hidden"])).await;
    assert_eq!(
        one(s, &person, answer(&c, true)).await.state,
        State::Applied
    );
    worker_presence(s, &["old"], true).await;
    s.on_archive_committee("old".parse().unwrap(), true, None)
        .await
        .unwrap();
    s.on_set_committee_visibility(
        "hidden".parse().unwrap(),
        ipc::CommitteeVisibilityOp::MakePrivate,
        None,
    )
    .await
    .unwrap();
    let more = one(s, &worker, request(Role::Secretary, &["studio"])).await;
    let applied = one(s, &person, answer(&more, true)).await;
    assert_eq!(applied.state, State::Applied, "{applied:?}");
    assert_eq!(more.retained, names(&["hidden"]));
    assert_eq!(more.committees, names(&["studio"]));
    assert!(more.question.contains("Ends for archived old."));
    let scopes = s
        .personal
        .as_ref()
        .unwrap()
        .list_secretary_scopes(None)
        .await
        .unwrap();
    assert_eq!(
        scopes[0]
            .state()
            .appointments
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        names(&["hidden", "studio"])
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn recorded_partial_scope_outlives_both_sessions() {
    for speaker in ["alice", "next"] {
        let dir = tempfile::tempdir().unwrap();
        let (server, front) = start(dir.path(), Arc::new(MemoryStore::new()), speaker).await;
        let s = front.primary();
        heartbeat(s, &["middle"]).await;
        seat(s, "middle", CommitteeSeatAction::Unseat).await;
        let worker = session(s, "run", "worker");
        let judge = if speaker == "alice" {
            local_person(true)
        } else {
            session(s, "judge", "next")
        };
        let c = one(s, &worker, request(Role::Secretary, &["studio", "middle"])).await;
        let partial = one(s, &judge, answer(&c, true)).await;
        assert_eq!(partial.pending, names(&["middle"]));
        s.store
            .set_session_state(
                if speaker == "alice" { "run" } else { "judge" },
                SessionState::Ended,
            )
            .unwrap();
        s.recover_appointments().await.unwrap();
        let pending = s.record(&c.id).unwrap().card;
        assert_eq!(pending.state, State::Approved, "{pending:?}");
        assert_eq!(pending.completed, names(&["studio"]));
        assert!(
            pending
                .reason
                .unwrap()
                .contains("senate appointment remove worker --all")
        );
        seat(s, "middle", CommitteeSeatAction::Join).await;
        s.recover_appointments().await.unwrap();
        let done = s.record(&c.id).unwrap().card;
        assert_eq!(done.state, State::Applied);
        assert!(done.reason.is_some());
        assert_eq!(done.completed, c.committees);
        assert_eq!(done.decided_by, partial.decided_by);
        server.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn retained_appointment_ended_during_partial_write_stays_ended() {
    retained_probe(false).await;
}

#[tokio::test]
async fn retained_appointment_stays_ended_at_sins_startup() {
    retained_probe(true).await;
}

async fn retained_probe(restart: bool) {
    let dir = tempfile::tempdir().unwrap();
    let log = Arc::new(MemoryStore::new());
    let (server, front) = start(dir.path(), log.clone(), "alice").await;
    let s = front.primary();
    heartbeat(s, &["middle"]).await;
    let worker = session(s, "run", "worker");
    let speaker = local_person(true);
    let c = one(s, &worker, request(Role::Secretary, &["studio"])).await;
    assert_eq!(
        one(s, &speaker, answer(&c, true)).await.state,
        State::Applied
    );
    seat(s, "middle", CommitteeSeatAction::Unseat).await;
    let more = one(s, &worker, request(Role::Secretary, &["middle"])).await;
    assert_eq!(more.retained, names(&["studio"]));
    assert_eq!(
        one(s, &speaker, answer(&more, true)).await.pending,
        names(&["middle"])
    );
    seat(s, "studio", CommitteeSeatAction::Unseat).await;
    seat(s, "studio", CommitteeSeatAction::Join).await;
    seat(s, "middle", CommitteeSeatAction::Join).await;
    let studio = "studio".parse().unwrap();
    assert!(
        s.verified_chair_info(&studio)
            .await
            .unwrap()
            .secretary(&c.senator)
            .is_none()
    );
    let (server, front) = if restart {
        drop(front);
        server.shutdown().await.unwrap();
        start(dir.path(), log, "alice").await
    } else {
        s.recover_appointments().await.unwrap();
        (server, front)
    };
    let s = front.primary();
    let info = s.verified_chair_info(&studio).await.unwrap();
    assert!(
        info.secretary(&c.senator).is_none(),
        "added by {:?}, request was {:?}",
        info.secretary(&c.senator),
        more
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn pending_card_reports_ended_retained_appointment() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = start(dir.path(), Arc::new(MemoryStore::new()), "alice").await;
    let s = front.primary();
    heartbeat(s, &["middle"]).await;
    let worker = session(s, "run", "worker");
    let speaker = local_person(true);
    let c = one(s, &worker, request(Role::Secretary, &["studio"])).await;
    one(s, &speaker, answer(&c, true)).await;
    seat(s, "middle", CommitteeSeatAction::Unseat).await;
    let more = one(s, &worker, request(Role::Secretary, &["middle"])).await;
    one(s, &speaker, answer(&more, true)).await;
    seat(s, "studio", CommitteeSeatAction::Unseat).await;
    s.recover_appointments().await.unwrap();
    let pending = s.record(&more.id).unwrap().card;
    assert_eq!(pending.state, State::Approved);
    assert!(
        pending
            .reason
            .unwrap()
            .contains("Ended since approval: studio")
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn review_replaced_recorded_change_does_not_expire() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = start(dir.path(), Arc::new(MemoryStore::new()), "alice").await;
    let s = front.primary();
    heartbeat(s, &["middle"]).await;
    seat(s, "middle", CommitteeSeatAction::Unseat).await;
    let worker = session(s, "run", "worker");
    let c = one(s, &worker, request(Role::Secretary, &["studio", "middle"])).await;
    let speaker = local_person(true);
    let partial = one(s, &speaker, answer(&c, true)).await;
    assert_eq!(partial.pending, names(&["middle"]));
    let remove = one(
        s,
        &speaker,
        Action::Desk {
            decision: Decision::ReviewRemoval {
                senator: c.senator.clone(),
                committee: None,
            },
        },
    )
    .await;
    assert_eq!(remove.committees, c.committees);
    assert!(remove.question.contains("pending changes for middle"));
    assert_eq!(
        one(s, &speaker, answer(&remove, true)).await.state,
        State::Applied
    );
    let mut r = s.record(&c.id).unwrap();
    assert!(r.recorded);
    r.card.expires_at = Utc::now();
    s.save_card(&r).unwrap();
    seat(s, "middle", CommitteeSeatAction::Join).await;
    s.recover_appointments().await.unwrap();
    assert_eq!(
        one(s, &speaker, answer(&c, true)).await.state,
        State::Superseded
    );
    for name in c.committees {
        assert!(
            s.verified_chair_info(&name)
                .await
                .unwrap()
                .secretary(&c.senator)
                .is_none()
        );
    }
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn review_archived_retry() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = start(dir.path(), Arc::new(MemoryStore::new()), "alice").await;
    let s = front.primary();
    heartbeat(s, &["old"]).await;
    let worker = session(s, "run", "worker");
    let person = local_person(true);
    let c = one(s, &worker, request(Role::Secretary, &["old"])).await;
    assert_eq!(
        one(s, &person, answer(&c, true)).await.state,
        State::Applied
    );
    worker_presence(s, &["old"], true).await;
    s.on_archive_committee("old".parse().unwrap(), true, None)
        .await
        .unwrap();
    let req = request(Role::Secretary, &["old", "studio"]);
    let first = one(s, &worker, req.clone()).await;
    assert!(first.question.contains("Ends for archived old."));
    let again = s.appointment_call(worker.clone(), req).await;
    s.on_archive_committee("old".parse().unwrap(), false, None)
        .await
        .unwrap();
    assert_eq!(
        one(s, &person, answer(&first, true)).await.state,
        State::Superseded
    );
    let second = one(s, &worker, request(Role::Secretary, &["studio"])).await;
    let mut r = s.record(&second.id).unwrap();
    r.card.state = State::Approved;
    r.card.decided_by = s.record(&c.id).unwrap().card.decided_by;
    r.card.decided_at = Some(Utc::now());
    s.save_card(&r).unwrap();
    s.on_set_committee_visibility(
        "studio".parse().unwrap(),
        ipc::CommitteeVisibilityOp::MakePrivate,
        None,
    )
    .await
    .unwrap();
    s.recover_appointments().await.unwrap();
    assert_eq!(s.record(&second.id).unwrap().card.state, State::Superseded);
    server.shutdown().await.unwrap();
    assert_eq!(read(again).id, first.id);
}

#[tokio::test]
async fn review_already_appointed_chair_has_no_second_card() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = start(dir.path(), Arc::new(MemoryStore::new()), "alice").await;
    let s = front.primary();
    let worker = session(s, "run", "worker");
    let a = one(s, &worker, request(Role::Chair, &["studio"])).await;
    assert_eq!(
        one(s, &local_person(true), answer(&a, true)).await.state,
        State::Applied
    );
    let b = s
        .appointment_call(worker, request(Role::Chair, &["studio"]))
        .await;
    assert!(b.error.unwrap().message.contains("already chairs"));
    assert!(s.store.active_appointments().unwrap().is_empty());
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn review_sent_after_speaker_returns() {
    let dir = tempfile::tempdir().unwrap();
    let log = Arc::new(MemoryStore::new());
    let (server, front) = start(dir.path(), log.clone(), "alice").await;
    let s = front.primary();
    let worker = session(s, "run", "worker");
    let c = one(s, &worker, request(Role::Secretary, &["studio"])).await;
    let mut r = s.record(&c.id).unwrap();
    r.card.decided_by = Some(Actor::Person {
        speaker: "alice".parse().unwrap(),
        machine: None,
        presence_checked: true,
    });
    r.card.decided_at = Some(Utc::now() - chrono::Duration::days(3));
    r.card.expires_at = Utc::now() - chrono::Duration::days(2);
    r.card.state = State::Approved;
    r.sent = true;
    s.save_card(&r).unwrap();
    drop(front);
    server.shutdown().await.unwrap();
    let (server, front) = start(dir.path(), log.clone(), "next").await;
    assert!(
        front
            .primary()
            .verified_me()
            .await
            .unwrap()
            .office
            .unwrap()
            .kind
            == senate_core::SenatorKind::Agent
    );
    drop(front);
    server.shutdown().await.unwrap();
    let (server, front) = start(dir.path(), log, "alice").await;
    let s = front.primary();
    session(s, "run", "worker");
    s.recover_appointments().await.unwrap();
    let result = s.record(&c.id).unwrap().card.state;
    let info = s.verified_chair_info(&c.committees[0]).await.unwrap();
    server.shutdown().await.unwrap();
    assert_eq!(result, State::Expired);
    assert!(info.secretary(&c.senator).is_none());
}

/// The Speaker names a secretary itself, with no session asking and none
/// running, for the committees it lists and no others.
#[tokio::test]
async fn the_speaker_names_a_secretary_for_chosen_committees() {
    let dir = tempfile::tempdir().unwrap();
    let (server, mut front) = start(dir.path(), Arc::new(MemoryStore::new()), "alice").await;
    front.user_presence_auth = false;
    let front = Arc::new(front);
    let s = front.primary();
    heartbeat(s, &["alpha", "middle", "zeta"]).await;
    let add = |who: &str, cs: &[&str]| Decision::ReviewAddition {
        senator: who.parse().unwrap(),
        committees: names(cs),
    };
    let card = device(
        &front,
        "person-terminal",
        add("worker", &["alpha", "middle"]),
    )
    .await;
    assert_eq!(card.question, "Allow worker to manage alpha, middle?");
    let again = device(&front, "app", add("worker", &["middle", "alpha"])).await;
    assert_eq!(again.id, card.id);
    let who = "worker".parse::<SenatorName>().unwrap();
    let held = async |c: &str| {
        let info = s.verified_chair_info(&c.parse().unwrap()).await.unwrap();
        info.secretary(&who).is_some()
    };
    assert!(!held("alpha").await, "naming it is not approving it");
    let done = device(&front, "person-terminal", approve(&card)).await;
    assert_eq!(done.state, State::Applied, "{done:?}");
    assert!(held("alpha").await && held("middle").await && !held("zeta").await);
    let more = device(&front, "app", add("worker", &["middle", "zeta"])).await;
    assert_eq!(more.committees, names(&["zeta"]));
    assert_eq!(more.retained, names(&["alpha", "middle"]));
    let done = device(&front, "app", approve(&more)).await;
    assert_eq!(done.state, State::Applied, "{done:?}");
    assert!(held("alpha").await && held("zeta").await);
    for (who, cs) in [
        ("worker", &["nowhere"][..]),
        ("worker", &[]),
        ("stranger", &["alpha"]),
        ("alice", &["alpha"]),
    ] {
        assert!(
            !device_error(&front, add(who, cs)).await.is_empty(),
            "{who} {cs:?}"
        );
    }
    // An agent cannot name one, for itself or another.
    let agent = session(s, "run", "worker");
    let action = Action::Desk {
        decision: add("next", &["alpha"]),
    };
    assert!(!s.appointment_call(agent, action).await.ok);
    server.shutdown().await.unwrap();
}
