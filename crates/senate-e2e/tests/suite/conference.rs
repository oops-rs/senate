#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common::*;
use senate_bridge::ipc::{Request, SessionSelector};
use senate_core::conference::{
    ConferenceDetail, ConferenceList, ConferenceRsvpAction, ConferenceSeatInput, ConferenceState,
    ConferenceSummary, PostConferenceEventResponse, SeatStatus,
};
use senate_core::{Address, CommitteeId, Kind, Locator, NewEvent};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cross_committee_conference_convenes_rsvps_posts_and_adjourns_over_bridge() {
    let world = World::start(60).await;
    let senate_c = CommitteeId::new("senate").unwrap();
    let commons_c = CommitteeId::new("commons").unwrap();

    world
        .hub()
        .append(NewEvent::new(
            senate_c.clone(),
            Kind::Request,
            person("bob"),
            "Open senate committee",
        ))
        .await
        .unwrap();
    world.hub().set_chair(&senate_c, path("bob")).await.unwrap();
    world
        .hub()
        .append(NewEvent::new(
            commons_c.clone(),
            Kind::Request,
            person("carol"),
            "Open commons committee",
        ))
        .await
        .unwrap();
    world
        .hub()
        .set_chair(&commons_c, path("carol"))
        .await
        .unwrap();

    let mut alice = world.laptop("alice");
    alice.open().await;
    let mut bob = world.laptop("bob");
    bob.open().await;
    let mut carol = world.laptop("carol");
    carol.open().await;
    world.settle().await;

    // 1. Alice convenes across senate::chair and commons::chair.
    let summary: ConferenceSummary = alice
        .ipc(Request::Conference(
            senate_bridge::ipc::ConferenceRequest::Convene {
                profile: None,
                review: Default::default(),
                session: SessionSelector::default(),
                topic: "Cross-committee release coordination".into(),
                seats: vec![
                    ConferenceSeatInput {
                        target: Locator::on(senate_c.clone(), Address::Chair),
                    },
                    ConferenceSeatInput {
                        target: Locator::on(commons_c.clone(), Address::Chair),
                    },
                ],
                linked_threads: vec![],
            },
        ))
        .await;
    assert_eq!(summary.state, ConferenceState::Convening);

    // 2. Bob attends, Carol delegates an ephemeral agent -> quorum InSession.
    let after_bob: ConferenceSummary = bob
        .ipc(Request::Conference(
            senate_bridge::ipc::ConferenceRequest::Rsvp {
                session: SessionSelector::default(),
                id: summary.id.clone(),
                action: ConferenceRsvpAction::Attend {
                    target: Some(Locator::on(senate_c.clone(), Address::Chair)),
                    participant: None,
                },
            },
        ))
        .await;
    assert_eq!(after_bob.state, ConferenceState::Convening);

    let after_carol: ConferenceSummary = carol
        .ipc(Request::Conference(
            senate_bridge::ipc::ConferenceRequest::Rsvp {
                session: SessionSelector::default(),
                id: summary.id.clone(),
                action: ConferenceRsvpAction::Delegate {
                    target: Some(Locator::on(commons_c.clone(), Address::Chair)),
                    senator: senator("commons-del"),
                    delegated_by: None,
                    brief: Some("Carry commons constraints".into()),
                    ephemeral: true,
                },
            },
        ))
        .await;
    assert_eq!(after_carol.state, ConferenceState::InSession);
    assert!(matches!(
        &after_carol.seats[1].status,
        SeatStatus::Seated {
            ephemeral: true,
            ..
        }
    ));

    // 3. Alice posts in the room; agent receives 1 push opportunity.
    let post: PostConferenceEventResponse = alice
        .ipc(Request::Conference(
            senate_bridge::ipc::ConferenceRequest::Post {
                session: SessionSelector::default(),
                id: summary.id.clone(),
                body: "Align on Friday cutoff".into(),
                to: vec![],
            },
        ))
        .await;
    assert_eq!(post.floor.round, 1);
    assert_eq!(post.push_targets, vec![senator("commons-del")]);

    // 4. Alice adjourns; verify summary, list visibility, and write-back.
    let adjourned: ConferenceSummary = alice
        .ipc(Request::Conference(
            senate_bridge::ipc::ConferenceRequest::Adjourn {
                decision: Default::default(),
                session: SessionSelector::default(),
                id: summary.id.clone(),
                summary: "Cutoff set to Friday 17:00".into(),
                decisions: vec!["Friday 17:00 freeze".into()],
                action_items: vec![],
            },
        ))
        .await;
    assert_eq!(adjourned.state, ConferenceState::Adjourned);

    let list: ConferenceList = bob
        .ipc(Request::Conference(
            senate_bridge::ipc::ConferenceRequest::List {
                session: SessionSelector::default(),
            },
        ))
        .await;
    assert!(list.conferences.iter().any(|c| c.id == summary.id));

    let detail: ConferenceDetail = alice
        .ipc(Request::Conference(
            senate_bridge::ipc::ConferenceRequest::Get {
                session: SessionSelector::default(),
                id: summary.id.clone(),
            },
        ))
        .await;
    assert_eq!(detail.summary.state, ConferenceState::Adjourned);
}

fn conference_cli(laptop: &Laptop) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_senate-e2e-cli"));
    senate_bridge::testenv::isolate_async(&mut cmd, &laptop.home)
        .current_dir(&laptop.work)
        .env("SENATE_HOME", laptop.paths.home())
        .kill_on_drop(true);
    cmd
}

async fn run_conference(laptop: &Laptop, args: &[&str]) -> String {
    let output = conference_cli(laptop)
        .args(["thread", "conference"])
        .args(args)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_from_cli_and_stdio_mcp_reaches_committee_memory() {
    use serde_json::{Value, json};
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let world = Setup::new().without_speaker().start().await;
    world
        .hub()
        .append(NewEvent::new(
            committee(),
            Kind::Note,
            person("alice"),
            "Open review",
        ))
        .await
        .unwrap();
    let mut alice = world.laptop("alice");
    alice.open().await;
    let mut bob = world.laptop("bob");
    bob.open().await;
    let inbox = bob.inbox("review");
    bob.session_start("review-session", &inbox).await;
    let created: ConferenceSummary = serde_json::from_str(
        &run_conference(
            &alice,
            &[
                "convene",
                "Version negotiation",
                "--origin",
                COMMITTEE,
                "--profile",
                "sol",
                "--seat",
                "senator::alice",
                "--seat",
                &format!("senator::{BOB_CLAUDE}"),
                "--sla",
                "0",
                "--json",
            ],
        )
        .await,
    )
    .unwrap();
    assert_eq!(created.profile.as_deref(), Some("sol"));
    let id = created.id.as_str();
    let signed = run_conference(&alice, &["signoff", id, "--stance", "approve", "--json"]).await;
    assert_eq!(
        serde_json::from_str::<Value>(&signed).unwrap()["signoffs"][0]["current"]["stance"],
        "approve"
    );
    let shown = run_conference(&alice, &["show", id, "--escalate-overdue"]).await;
    assert!(
        shown.contains(BOB_CLAUDE) && (shown.contains("Overdue") || shown.contains("逾期")),
        "{shown}"
    );

    // Negotiate the real stdio protocol and submit the other seat's review as its agent.
    let mut child = conference_cli(&bob)
        .arg("mcp")
        .env("CLAUDE_CODE_SESSION_ID", "review-session")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"review-test","version":"1"}}});
    input
        .write_all(format!("{init}\n").as_bytes())
        .await
        .unwrap();
    let init: Value = serde_json::from_str(
        &tokio::time::timeout(WAIT, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "senate");
    let ready = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    let call = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"conference","arguments":{"action":"signoff","conference_id":id,"stance":"concern","note":"Keep legacy decoding"}}});
    input
        .write_all(format!("{ready}\n{call}\n").as_bytes())
        .await
        .unwrap();
    let reply: Value = serde_json::from_str(
        &tokio::time::timeout(WAIT, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    let review: Value = serde_json::from_str(text).unwrap_or_else(|_| panic!("{reply}"));
    assert_eq!(
        review["signoffs"][1]["current"]["note"],
        "Keep legacy decoding"
    );
    let call = json!({
        "jsonrpc":"2.0", "id":3, "method":"tools/call",
        "params":{"name":"conference", "arguments":{
            "action":"convene", "topic":"Delegate profile roundtrip", "profile":"reviewer",
            "seats":[format!("senator::{BOB_CLAUDE}")],
        }},
    });
    input
        .write_all(format!("{call}\n").as_bytes())
        .await
        .unwrap();
    let reply: Value = serde_json::from_str(
        &tokio::time::timeout(WAIT, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    let review: Value = serde_json::from_str(text).unwrap_or_else(|_| panic!("{reply}"));
    assert_eq!(review["profile"], "reviewer");
    // `read` with `after` returns only newer events and where to go on.
    let mut next_after = 0;
    for (rpc, after) in [(4, None), (5, Some(()))] {
        let mut arguments = json!({"action":"read", "id": id});
        if after.is_some() {
            arguments["after"] = json!(next_after);
        }
        let call = json!({"jsonrpc":"2.0", "id":rpc, "method":"tools/call",
            "params":{"name":"conference", "arguments": arguments}});
        input
            .write_all(format!("{call}\n").as_bytes())
            .await
            .unwrap();
        let reply: Value = serde_json::from_str(
            &tokio::time::timeout(WAIT, lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        let read: Value = serde_json::from_str(text).unwrap_or_else(|_| panic!("{reply}"));
        let events = read["events"].as_array().unwrap();
        assert!(
            read["floor"].is_object() && read["signoffs"].is_array(),
            "{read}"
        );
        if after.is_none() {
            assert!(!events.is_empty(), "{read}");
            next_after = read["next_after"].as_u64().unwrap();
            assert_eq!(events.last().unwrap()["seq"].as_u64(), Some(next_after));
        } else {
            assert!(events.is_empty(), "{read}");
            assert_eq!(read["next_after"].as_u64(), Some(next_after));
        }
    }
    drop(input);
    child.wait().await.unwrap();

    let closed = run_conference(
        &alice,
        &[
            "adjourn",
            id,
            "Keep both decoders",
            "--record-decision",
            "--json",
        ],
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&closed).unwrap()["state"],
        "adjourned"
    );
    let hits = world
        .hub()
        .memory_search(&committee(), id, 10, false)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    let record = world
        .hub()
        .get(&committee(), hits[0].point.refs[0])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.kind, Kind::Decision);
    assert!(record.body.contains("Keep legacy decoding"));
    bob.close().await;
    alice.close().await;
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conference_notifications_reach_home_sessions_and_replay_privately() {
    use senate_bridge::ipc::ConferenceRequest;
    use senate_core::conference::Stance;

    let world = Setup::new().locale(senate_core::Locale::En).start().await;
    let alpha = CommitteeId::new("alpha").unwrap();
    let beta = CommitteeId::new("beta").unwrap();
    let mut a = world.laptop("alice");
    let mut b = world.laptop("bob");
    a.config.conference.profile = Some("sol".into());
    b.config.conference.profile = Some("local-profile".into());
    let mut c = world.laptop("carol");
    for (laptop, committee) in [(&mut a, &alpha), (&mut b, &beta), (&mut c, &alpha)] {
        std::fs::write(laptop.work.join(".senate/committee"), committee.as_str()).unwrap();
        laptop.open().await;
    }
    let a_inbox = a.inbox("in");
    let b_inbox = b.inbox("in");
    let c_inbox = c.inbox("in");
    a.session_start_as("a", &a_inbox, "chair-a").await;
    b.session_start_as("b", &b_inbox, "chair-b").await;
    c.session_start_as("c", &c_inbox, "senator-c").await;
    world
        .hub()
        .set_chair(&alpha, path("chair-a"))
        .await
        .unwrap();
    world.hub().set_chair(&beta, path("chair-b")).await.unwrap();

    let a_session = SessionSelector {
        session_id: Some("a".into()),
        ..Default::default()
    };
    let b_session = SessionSelector {
        session_id: Some("b".into()),
        ..Default::default()
    };
    let a_seat = Locator::on(alpha.clone(), Address::Chair);
    let b_seat = Locator::on(beta.clone(), Address::Chair);
    let topic = "Private quorum test";
    let opened: ConferenceSummary = a
        .ipc(Request::Conference(ConferenceRequest::Convene {
            profile: None,
            review: Default::default(),
            session: a_session.clone(),
            topic: topic.into(),
            seats: vec![
                ConferenceSeatInput {
                    target: a_seat.clone(),
                },
                ConferenceSeatInput {
                    target: b_seat.clone(),
                },
            ],
            linked_threads: vec![],
        }))
        .await;
    assert_eq!(opened.state, ConferenceState::Convening);
    let invitation = b_inbox
        .wait_for("Conference invited: Private quorum test")
        .await;
    for part in [
        "`sol`",
        "project cwd",
        "response=delegate",
        "ephemeral=true",
    ] {
        assert!(invitation.contains(part), "{invitation}");
    }

    let id = opened.id;
    for (laptop, session, target) in [(&a, &a_session, a_seat), (&b, &b_session, b_seat)] {
        let _: ConferenceSummary = laptop
            .ipc(Request::Conference(ConferenceRequest::Rsvp {
                session: session.clone(),
                id: id.clone(),
                action: ConferenceRsvpAction::Attend {
                    target: Some(target),
                    participant: None,
                },
            }))
            .await;
    }
    let quorum = "Conference in session (quorum reached)";
    let push = a_inbox.wait_for(quorum).await;
    assert!(push.contains(&format!("[senate · {id} · seq ")), "{push}");
    assert!(
        push.contains("↳ Reply with mcp__senate__conference(action=\"post\""),
        "{push}"
    );
    b_inbox.wait_for(quorum).await;

    let body = "Only the beta chair should get this post";
    let post: PostConferenceEventResponse = a
        .ipc(Request::Conference(ConferenceRequest::Post {
            session: a_session.clone(),
            id: id.clone(),
            body: body.into(),
            to: vec![senator("chair-b"), senator("chair-a"), senator("senator-c")],
        }))
        .await;
    assert_eq!(post.push_targets, vec![senator("chair-b")]);
    let pushed = b_inbox.wait_for(body).await;
    assert!(pushed.contains(&format!("[senate · {id} · seq {} · from ", post.event.seq)));

    let signoff = Request::Conference(ConferenceRequest::Signoff {
        session: b_session,
        id: id.clone(),
        stance: Stance::Approve,
        note: None,
        target: None,
    });
    let _: ConferenceSummary = b.ipc(signoff.clone()).await;
    let _: ConferenceSummary = b.ipc(signoff).await;
    a_inbox.wait_for("signed off for beta::chair").await;

    b.close().await;
    let _: ConferenceSummary = a
        .ipc(Request::Conference(ConferenceRequest::Adjourn {
            decision: Default::default(),
            session: a_session,
            id: id.clone(),
            summary: "Private adjournment".into(),
            decisions: vec![],
            action_items: vec![],
        }))
        .await;
    let closed = a_inbox.wait_for("Private adjournment").await;
    assert!(closed.contains("↳ Conference adjourned. Read"));
    b.open().await;
    let replayed = b_inbox.wait_for("Private adjournment").await;
    assert!(replayed.contains(&format!("[senate · {id} · seq ")));

    // A later message on Carol's normal stream proves it was receiving live
    // events while the conference ran, including on the convener's committee.
    let marker = "Public event after private conference";
    world
        .hub()
        .append(NewEvent::new(alpha, Kind::Note, person("alice"), marker).to(senator("senator-c")))
        .await
        .unwrap();
    c_inbox.wait_for(marker).await;
    assert!(
        c_inbox
            .messages()
            .iter()
            .all(|message| !message.contains(id.as_str()))
    );
    assert!(
        a_inbox
            .messages()
            .iter()
            .all(|message| !message.contains(body))
    );
    for (inbox, needle) in [
        (&a_inbox, quorum),
        (&b_inbox, body),
        (&a_inbox, "signed off for beta::chair"),
        (&a_inbox, "Private adjournment"),
        (&b_inbox, "Private adjournment"),
    ] {
        assert_eq!(
            inbox
                .messages()
                .iter()
                .map(|message| message.matches(needle).count())
                .sum::<usize>(),
            1
        );
    }
}

/// The reported room, over a real server and daemon: one person (alice)
/// convenes; her two chair agents, `chair-a` on alpha and `chair-b` on
/// beta, sit in it from one laptop. Returns the laptop, both inboxes and
/// the room.
async fn two_chairs_of_one_person(
    world: &World,
) -> (Laptop, FakeInbox, FakeInbox, senate_core::ConferenceId) {
    use senate_bridge::ipc::ConferenceRequest;
    let alpha = CommitteeId::new("alpha").unwrap();
    let beta = CommitteeId::new("beta").unwrap();
    let mut a = world.laptop("alice");
    std::fs::write(a.work.join(".senate/committee"), "alpha\n").unwrap();
    a.open().await;
    let a_inbox = a.inbox("chair-a");
    let b_inbox = a.inbox("chair-b");
    a.session_start_as("a", &a_inbox, "chair-a").await;
    let alpha_work = a.work.clone();
    a.work = a.home.join("beta-work");
    std::fs::create_dir_all(a.work.join(".senate")).unwrap();
    std::fs::write(a.work.join(".senate/committee"), "beta\n").unwrap();
    a.session_start_as("b", &b_inbox, "chair-b").await;
    a.work = alpha_work;
    world
        .hub()
        .set_chair(&alpha, path("chair-a"))
        .await
        .unwrap();
    world.hub().set_chair(&beta, path("chair-b")).await.unwrap();
    let seats = [
        Locator::on(alpha.clone(), Address::Chair),
        Locator::on(beta.clone(), Address::Chair),
    ];
    let opened: ConferenceSummary = a
        .ipc(Request::Conference(ConferenceRequest::Convene {
            profile: None,
            review: Default::default(),
            session: SessionSelector::default(),
            topic: "Joint report".into(),
            seats: seats
                .iter()
                .map(|target| ConferenceSeatInput {
                    target: target.clone(),
                })
                .collect(),
            linked_threads: vec![],
        }))
        .await;
    for (session, target) in ["a", "b"].into_iter().zip(seats) {
        let _: ConferenceSummary = a
            .ipc(Request::Conference(ConferenceRequest::Rsvp {
                session: Laptop::session(session),
                id: opened.id.clone(),
                action: ConferenceRsvpAction::Attend {
                    target: Some(target),
                    participant: None,
                },
            }))
            .await;
    }
    let quorum = "Conference in session (quorum reached)";
    a_inbox.wait_for(quorum).await;
    b_inbox.wait_for(quorum).await;
    (a, a_inbox, b_inbox, opened.id)
}

async fn chair_post(
    laptop: &Laptop,
    id: &senate_core::ConferenceId,
    from: &str,
    to: &str,
    body: &str,
) -> PostConferenceEventResponse {
    laptop
        .ipc(Request::Conference(
            senate_bridge::ipc::ConferenceRequest::Post {
                session: Laptop::session(from),
                id: id.clone(),
                body: body.into(),
                to: vec![senator(to)],
            },
        ))
        .await
}

/// Reproduction: the floor spends its one hop on the first addressed post.
/// The reply addressed back is stored with no push target and, before the
/// fix, never reached the other chair's session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_addressed_reply_reaches_the_other_chair_after_the_floor_hop_is_spent() {
    let world = Setup::new().locale(senate_core::Locale::En).start().await;
    let (a, a_inbox, b_inbox, id) = two_chairs_of_one_person(&world).await;
    let first = chair_post(&a, &id, "a", "chair-b", "Draft v1 is up").await;
    assert_eq!(first.push_targets, vec![senator("chair-b")]);
    assert_eq!(first.floor.agent_hops_remaining, 0);
    b_inbox.wait_for("Draft v1 is up").await;
    let reply = chair_post(&a, &id, "b", "chair-a", "Two fixes needed in section 3").await;
    assert!(reply.push_targets.is_empty());
    let pushed = a_inbox.wait_for("Two fixes needed in section 3").await;
    assert!(
        pushed.contains(&format!("[senate · {id} · seq {} · from ", reply.event.seq)),
        "{pushed}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn addressed_room_posts_are_bounded_deduplicated_and_read_incrementally() {
    use senate_bridge::ipc::{ConferenceCatchUp, ConferencePosted, ConferenceRequest, ThreadReply};
    let world = Setup::new().locale(senate_core::Locale::En).start().await;
    let (a, a_inbox, b_inbox, id) = two_chairs_of_one_person(&world).await;
    let post = |from: &'static str, to: &'static str, body: String| {
        let a = &a;
        let id = id.clone();
        async move {
            let posted: ConferencePosted = a
                .ipc(Request::Conference(ConferenceRequest::Post {
                    session: Laptop::session(from),
                    id,
                    body,
                    to: vec![senator(to)],
                }))
                .await;
            posted
        }
    };
    let count = |inbox: &FakeInbox, needle: &str| {
        inbox
            .messages()
            .iter()
            .map(|m| m.matches(needle).count())
            .sum::<usize>()
    };

    // The floor's hop, then two posts that cross: each reaches its
    // addressee once and never its sender.
    let hop = post("a", "chair-b", "hop: draft v1".into()).await;
    assert_eq!(hop.response.push_targets, vec![senator("chair-b")]);
    assert!(hop.addressed.is_empty());
    let (to_b, to_a) = tokio::join!(
        post("a", "chair-b", "cross: a to b".into()),
        post("b", "chair-a", "cross: b to a".into()),
    );
    assert_eq!(to_b.addressed, vec![senator("chair-b")]);
    assert_eq!(to_a.addressed, vec![senator("chair-a")]);
    b_inbox.wait_for("cross: a to b").await;
    a_inbox.wait_for("cross: b to a").await;

    // A reply loop: each chair is notified at most 3 times this round.
    // chair-b has had 1 (the hop is the floor's), chair-a 1.
    let mut last = to_a.response.event.seq;
    for n in 0..6 {
        let (from, to) = if n % 2 == 0 {
            ("a", "chair-b")
        } else {
            ("b", "chair-a")
        };
        let posted = post(from, to, format!("loop {n}")).await;
        let reached = n < 4;
        assert_eq!(posted.addressed.is_empty(), !reached, "loop {n}");
        assert_eq!(posted.held.is_empty(), reached, "loop {n}");
        last = posted.response.event.seq;
    }
    a_inbox.wait_for("loop 3").await;
    let notice = b_inbox.wait_for("loop 2").await;
    assert!(notice.contains("notification 3 of 3"), "{notice}");
    assert!(notice.contains("That was the last this round"), "{notice}");
    // A person's post opens a round. It reaches chair-b after the held
    // posts in the room's order, so had they been pushed, they would be
    // in by now.
    let human: PostConferenceEventResponse = a
        .ipc(Request::Conference(ConferenceRequest::Post {
            session: SessionSelector::default(),
            id: id.clone(),
            body: "person: new round".into(),
            to: vec![senator("chair-b")],
        }))
        .await;
    assert_eq!(human.floor.round, 1);
    b_inbox.wait_for("person: new round").await;
    a_inbox.wait_for("loop 3").await;
    assert_eq!(count(&b_inbox, "loop 4"), 0);
    assert_eq!(count(&a_inbox, "loop 5"), 0);
    for needle in ["hop: draft v1", "cross: a to b", "loop 0", "loop 2"] {
        assert_eq!(count(&b_inbox, needle), 1, "{needle}");
        assert_eq!(count(&a_inbox, needle), 0, "{needle}");
    }
    for needle in ["cross: b to a", "loop 1", "loop 3"] {
        assert_eq!(count(&a_inbox, needle), 1, "{needle}");
    }
    // The new round: the floor's hop goes first, then Senate's count
    // starts again.
    let hop = post("a", "chair-b", "round 1: hop".into()).await;
    assert_eq!(hop.response.push_targets, vec![senator("chair-b")]);
    assert!(hop.addressed.is_empty());
    let renewed = post("b", "chair-a", "round 1: renewed".into()).await;
    assert!(renewed.response.push_targets.is_empty());
    assert_eq!(renewed.addressed, vec![senator("chair-a")]);
    let notice = a_inbox.wait_for("round 1: renewed").await;
    assert!(notice.contains("notification 1 of 3"), "{notice}");

    // Incremental read: only what came after `after`, with the floor.
    let read = |session: &'static str, after: senate_core::Seq| {
        let a = &a;
        let id = id.clone();
        async move {
            let read: ConferenceCatchUp = a
                .ipc(Request::Conference(ConferenceRequest::Read {
                    session: Laptop::session(session),
                    id,
                    after,
                }))
                .await;
            read
        }
    };
    let caught = read("b", last).await;
    let seqs: Vec<_> = caught.events.iter().map(|e| e.seq).collect();
    assert_eq!(
        seqs,
        vec![
            human.event.seq,
            hop.response.event.seq,
            renewed.response.event.seq
        ]
    );
    assert_eq!(caught.next_after, renewed.response.event.seq);
    assert_eq!(caught.summary.floor.round, 1);
    assert!(read("b", caught.next_after).await.events.is_empty());

    // `thread` on the room reads it from a seq for an attendee.
    let thread = Request::Thread {
        session: Laptop::session("a"),
        committee: Some(id.as_committee_id()),
        thread: last,
        mark_seen: false,
    };
    let room: ThreadReply = a.ipc(thread.clone()).await;
    assert_eq!(room.events[0].seq, last);
    assert_eq!(room.events.len(), 4);

    // Someone else's session is refused, by the server.
    let mut c = world.laptop("carol");
    std::fs::write(c.work.join(".senate/committee"), "alpha\n").unwrap();
    c.open().await;
    let c_inbox = c.inbox("in");
    c.session_start_as("c", &c_inbox, "senator-c").await;
    let refused = c
        .try_ipc::<ThreadReply>(Request::Thread {
            session: Laptop::session("c"),
            committee: Some(id.as_committee_id()),
            thread: last,
            mark_seen: false,
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("403"), "{refused}");
    let refused = c
        .try_ipc::<ConferenceCatchUp>(Request::Conference(ConferenceRequest::Read {
            session: Laptop::session("c"),
            id: id.clone(),
            after: senate_core::Seq::ZERO,
        }))
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("403"), "{refused}");

    // Adjourned: read-only replay still serves the attendee.
    let _: ConferenceSummary = a
        .ipc(Request::Conference(ConferenceRequest::Adjourn {
            decision: Default::default(),
            session: SessionSelector::default(),
            id: id.clone(),
            summary: "Report agreed".into(),
            decisions: vec![],
            action_items: vec![],
        }))
        .await;
    let replay = read("b", renewed.response.event.seq).await;
    assert_eq!(replay.summary.state, ConferenceState::Adjourned);
    assert!(
        replay
            .events
            .iter()
            .any(|e| e.body.contains("Report agreed"))
    );
    let room: ThreadReply = a.ipc(thread).await;
    assert_eq!(room.events[0].seq, last);
    c.close().await;
}
