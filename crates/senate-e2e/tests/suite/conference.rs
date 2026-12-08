#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common::*;
use senate_bridge::ipc::{Request, SessionSelector};
use senate_core::conference::{
    ConferenceDetail, ConferenceList, ConferenceRsvpAction, ConferenceSeatInput, ConferenceState,
    ConferenceSummary, PostConferenceEventResponse, SeatStatus,
};
use senate_core::{Address, CommitteeId, Hub, Kind, Locator, NewEvent};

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
