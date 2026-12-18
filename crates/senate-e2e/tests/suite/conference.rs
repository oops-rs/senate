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

/// One person runs two sessions, chairs of two committees, in one
/// conference. `alpha_rsvp` is the alpha chair's RSVP, sent first.
struct TwoChairs {
    world: World,
    laptop: Laptop,
    id: senate_core::ConferenceId,
    alpha_seat: Locator,
    beta_seat: Locator,
    alpha: SessionSelector,
    beta: SessionSelector,
}

impl TwoChairs {
    async fn convene(extra_seats: Vec<Locator>) -> Self {
        use senate_bridge::ipc::ConferenceRequest;

        let world = Setup::new().locale(senate_core::Locale::En).start().await;
        let alpha_c = CommitteeId::new("alpha").unwrap();
        let beta_c = CommitteeId::new("beta").unwrap();
        let mut laptop = world.laptop("alice");
        laptop.open().await;
        let inbox = laptop.inbox("in");
        // Each session's committee comes from its checkout.
        let home_work = laptop.work.clone();
        for (session, agent, committee) in [("sa", "chair-a", &alpha_c), ("sb", "chair-b", &beta_c)]
        {
            let work = home_work.join(session);
            std::fs::create_dir_all(work.join(".senate")).unwrap();
            std::fs::write(work.join(".senate/committee"), committee.as_str()).unwrap();
            laptop.work = work;
            laptop.session_start_as(session, &inbox, agent).await;
        }
        laptop.work = home_work;
        world
            .hub()
            .set_chair(&alpha_c, path("chair-a"))
            .await
            .unwrap();
        world
            .hub()
            .set_chair(&beta_c, path("chair-b"))
            .await
            .unwrap();

        let alpha = SessionSelector {
            session_id: Some("sa".into()),
            ..Default::default()
        };
        let beta = SessionSelector {
            session_id: Some("sb".into()),
            ..Default::default()
        };
        let alpha_seat = Locator::on(alpha_c, Address::Chair);
        let beta_seat = Locator::on(beta_c, Address::Chair);
        let mut seats = vec![
            ConferenceSeatInput {
                target: alpha_seat.clone(),
            },
            ConferenceSeatInput {
                target: beta_seat.clone(),
            },
        ];
        seats.extend(
            extra_seats
                .into_iter()
                .map(|target| ConferenceSeatInput { target }),
        );
        let opened: ConferenceSummary = laptop
            .ipc(Request::Conference(ConferenceRequest::Convene {
                profile: None,
                review: Default::default(),
                session: alpha.clone(),
                topic: "Two chairs, one person".into(),
                seats,
                linked_threads: vec![],
            }))
            .await;
        Self {
            world,
            laptop,
            id: opened.id,
            alpha_seat,
            beta_seat,
            alpha,
            beta,
        }
    }

    async fn rsvp(
        &self,
        session: &SessionSelector,
        action: ConferenceRsvpAction,
    ) -> Result<ConferenceSummary, senate_bridge::ipc::ClientError> {
        self.laptop
            .try_ipc(Request::Conference(
                senate_bridge::ipc::ConferenceRequest::Rsvp {
                    session: session.clone(),
                    id: self.id.clone(),
                    action,
                },
            ))
            .await
    }

    async fn attend(
        &self,
        session: &SessionSelector,
        target: Option<Locator>,
    ) -> Result<ConferenceSummary, senate_bridge::ipc::ClientError> {
        self.rsvp(
            session,
            ConferenceRsvpAction::Attend {
                target,
                participant: None,
            },
        )
        .await
    }

    async fn summary(&self) -> ConferenceSummary {
        let detail: ConferenceDetail = self
            .laptop
            .ipc(Request::Conference(
                senate_bridge::ipc::ConferenceRequest::Get {
                    session: self.alpha.clone(),
                    id: self.id.clone(),
                },
            ))
            .await;
        detail.summary
    }

    async fn stop(mut self) {
        self.laptop.close().await;
        self.world.stop().await;
    }
}

fn seated_in(summary: &ConferenceSummary, target: &Locator) -> Option<Address> {
    let seat = summary.seats.iter().find(|s| &s.target == target)?;
    match &seat.status {
        SeatStatus::Seated { participant, .. } => Some(participant.clone()),
        _ => None,
    }
}

/// The order seen in conf-01ma4srz9e8spyn9fgx6s8nw89: the alpha chair sits
/// first, then the beta chair (the same person's other session) RSVPs with
/// no target. Each awaited call completes before the next is sent, so the
/// order is fixed without sleeps.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn untargeted_rsvp_by_a_second_chair_of_one_person_takes_its_own_seat() {
    let t = TwoChairs::convene(vec![]).await;
    t.attend(&t.alpha, Some(t.alpha_seat.clone()))
        .await
        .unwrap();

    let after = t.attend(&t.beta, None).await.unwrap();

    assert_eq!(
        seated_in(&after, &t.alpha_seat),
        Some(senator("chair-a")),
        "the beta chair's untargeted RSVP must not replace the alpha chair"
    );
    assert_eq!(seated_in(&after, &t.beta_seat), Some(senator("chair-b")));
    assert_eq!(after.state, ConferenceState::InSession);
    t.stop().await;
}

/// Two seats fit the beta chair on its own committee: no guess, nothing
/// changes, and the refusal names both. A person's own untargeted RSVP,
/// holding no seat by role, is refused the same way. Naming the seat works.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_untargeted_rsvp_that_fits_several_seats_or_none_is_refused_and_changes_nothing() {
    let beta_c = CommitteeId::new("beta").unwrap();
    let second = Locator::on(beta_c, senator("chair-b"));
    let t = TwoChairs::convene(vec![second.clone()]).await;
    t.attend(&t.alpha, Some(t.alpha_seat.clone()))
        .await
        .unwrap();
    let before = t.summary().await;

    let refused = t.attend(&t.beta, None).await.unwrap_err().to_string();
    for part in [t.beta_seat.to_string(), second.to_string()] {
        assert!(refused.contains(&part), "{refused}");
    }
    let person = t
        .attend(&SessionSelector::default(), None)
        .await
        .unwrap_err()
        .to_string();
    assert!(person.contains(&t.alpha_seat.to_string()), "{person}");
    assert_eq!(t.summary().await.seats, before.seats);

    let named = t.attend(&t.beta, Some(t.beta_seat.clone())).await.unwrap();
    assert_eq!(seated_in(&named, &t.beta_seat), Some(senator("chair-b")));
    assert_eq!(seated_in(&named, &t.alpha_seat), Some(senator("chair-a")));
    t.stop().await;
}

/// Untargeted delegation resolves the delegator's own seat; quorum follows;
/// each sign-off is the signer's and lands on its own seat only; a re-attend
/// with an explicit target keeps the seat; an adjourned room stays as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn untargeted_delegation_quorum_and_signoffs_follow_each_seats_holder() {
    use senate_bridge::ipc::ConferenceRequest;
    use senate_core::conference::Stance;

    let t = TwoChairs::convene(vec![]).await;
    let first = t.attend(&t.alpha, None).await.unwrap();
    assert_eq!(seated_in(&first, &t.alpha_seat), Some(senator("chair-a")));
    assert_eq!(first.state, ConferenceState::Convening);

    let delegated = t
        .rsvp(
            &t.beta,
            ConferenceRsvpAction::Delegate {
                target: None,
                senator: senator("beta-del"),
                delegated_by: None,
                brief: Some("Carry beta's constraints".into()),
                ephemeral: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(delegated.state, ConferenceState::InSession);
    assert_eq!(
        seated_in(&delegated, &t.alpha_seat),
        Some(senator("chair-a"))
    );
    let beta = delegated
        .seats
        .iter()
        .find(|s| s.target == t.beta_seat)
        .unwrap();
    assert_eq!(
        beta.status,
        SeatStatus::Seated {
            participant: senator("beta-del"),
            delegated_by: Some(senator("chair-b")),
            ephemeral: true,
        }
    );

    let sign = |session: &SessionSelector, target: Option<Locator>| {
        Request::Conference(ConferenceRequest::Signoff {
            session: session.clone(),
            id: t.id.clone(),
            stance: Stance::Approve,
            note: None,
            target,
        })
    };
    let signed: ConferenceSummary = t.laptop.ipc(sign(&t.alpha, None)).await;
    let alpha = signed
        .seats
        .iter()
        .find(|s| s.target == t.alpha_seat)
        .unwrap();
    assert_eq!(alpha.signoffs.len(), 1);
    assert_eq!(alpha.signoffs[0].by, senator("chair-a"));
    // The beta chair delegated its seat and holds no other: it signs for none.
    for target in [None, Some(t.alpha_seat.clone()), Some(t.beta_seat.clone())] {
        assert!(
            t.laptop
                .try_ipc::<ConferenceSummary>(sign(&t.beta, target))
                .await
                .is_err()
        );
    }
    let again = t
        .attend(&t.alpha, Some(t.alpha_seat.clone()))
        .await
        .unwrap();
    assert_eq!(seated_in(&again, &t.alpha_seat), Some(senator("chair-a")));
    let after = t.summary().await;
    let beta = after
        .seats
        .iter()
        .find(|s| s.target == t.beta_seat)
        .unwrap();
    assert!(beta.signoffs.is_empty());

    let _: ConferenceSummary = t
        .laptop
        .ipc(Request::Conference(ConferenceRequest::Adjourn {
            decision: Default::default(),
            session: t.alpha.clone(),
            id: t.id.clone(),
            summary: "Closed".into(),
            decisions: vec![],
            action_items: vec![],
        }))
        .await;
    let closed = t.summary().await;
    assert_eq!(closed.state, ConferenceState::Adjourned);
    assert!(t.attend(&t.beta, None).await.is_err());
    assert!(t.attend(&t.beta, Some(t.beta_seat.clone())).await.is_err());
    assert_eq!(t.summary().await.seats, closed.seats);
    t.stop().await;
}

/// `senate thread conference rsvp <id>` with no `--target`, run outside
/// any session: the person holds neither chair seat by role, so it changes
/// nothing and names the targets. Their agents' sessions take the same IPC
/// path (`ConferenceRequest::Rsvp`), tested above; this harness gives every
/// session one process, so it cannot pick one by peer here. Naming a
/// `--target` still works from the CLI.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cli_rsvp_without_a_target_names_the_choices_and_with_one_attends() {
    let t = TwoChairs::convene(vec![]).await;
    t.attend(&t.alpha, Some(t.alpha_seat.clone()))
        .await
        .unwrap();
    let before = t.summary().await;

    let refused = conference_cli(&t.laptop)
        .args(["thread", "conference", "rsvp", t.id.as_str()])
        .output()
        .await
        .unwrap();
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    for seat in [&t.alpha_seat, &t.beta_seat] {
        assert!(stderr.contains(&seat.to_string()), "{stderr}");
    }
    assert_eq!(t.summary().await.seats, before.seats);

    let target = t.beta_seat.to_string();
    let named = run_conference(
        &t.laptop,
        &["rsvp", t.id.as_str(), "--target", &target, "--json"],
    )
    .await;
    let after: ConferenceSummary = serde_json::from_str(&named).unwrap();
    assert_eq!(seated_in(&after, &t.alpha_seat), Some(senator("chair-a")));
    assert_eq!(seated_in(&after, &t.beta_seat), Some(person("alice")));
    t.stop().await;
}

/// The stdio MCP `conference` tool, as the beta chair's session, after the
/// alpha chair sat: `rsvp` with no `target` takes the beta chair seat.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_rsvp_without_a_target_takes_the_sessions_own_seat() {
    use serde_json::{Value, json};
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let t = TwoChairs::convene(vec![]).await;
    t.attend(&t.alpha, Some(t.alpha_seat.clone()))
        .await
        .unwrap();
    let mut child = conference_cli(&t.laptop)
        .arg("mcp")
        .env("CLAUDE_CODE_SESSION_ID", "sb")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"rsvp-test","version":"1"}}});
    let ready = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    let call = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"conference","arguments":{"action":"rsvp","id":t.id,"response":"attend"}}});
    input
        .write_all(format!("{init}\n{ready}\n{call}\n").as_bytes())
        .await
        .unwrap();
    let mut reply = Value::Null;
    while reply["id"] != 2 {
        reply = serde_json::from_str(
            &tokio::time::timeout(WAIT, lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap();
    }
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    let after: ConferenceSummary = serde_json::from_str(text).unwrap_or_else(|_| panic!("{reply}"));
    assert_eq!(seated_in(&after, &t.alpha_seat), Some(senator("chair-a")));
    assert_eq!(seated_in(&after, &t.beta_seat), Some(senator("chair-b")));
    drop(input);
    child.wait().await.unwrap();
    t.stop().await;
}
