#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/common.rs"]
mod common;

use common::{ALICE, BOB, CAROL, TestServer, name, path, person_addr};
use eventsource_stream::Eventsource;
use futures::StreamExt;
use reqwest::{Method, StatusCode};
use senate_core::api::{EventsPage, Me};
use senate_core::conference::{
    AdjournConferenceRequest, ConferenceActionItem, ConferenceDetail, ConferenceList,
    ConferenceReportPayload, ConferenceRsvpAction, ConferenceSeatInput, ConferenceState,
    ConferenceSummary, CreateConferenceRequest, LinkedThread, PostConferenceEventRequest,
    PostConferenceEventResponse, SeatStatus, conference_adjourn_path, conference_events_path,
    conference_path, conference_rsvp_path, conference_start_path, conference_stream_path,
    conferences_path,
};
use senate_core::{Address, CommitteeId, Event, Kind, Locator, NewEvent, Seq, meta};
use serde_json::json;

fn cid(raw: &str) -> CommitteeId {
    CommitteeId::new(raw).unwrap()
}

async fn setup_committee_with_chair(
    server: &TestServer,
    committee: &CommitteeId,
    token: &str,
    creator: &str,
    chair: &str,
) -> Seq {
    let appended = server
        .post_event(
            token,
            &NewEvent::new(
                committee.clone(),
                Kind::Request,
                person_addr(creator),
                format!("Setup {committee}"),
            ),
        )
        .await;
    assert_eq!(appended.status(), StatusCode::OK);
    let body: senate_core::api::AppendResponse = appended.json().await.unwrap();

    let res = server
        .request(Method::PUT, &senate_core::api::chair_path(committee), token)
        .json(&senate_core::api::SetChair {
            senator: path(chair),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    body.event.seq
}

#[tokio::test]
async fn w4_s1_convene_attend_delegate_quorum_in_session_and_sse() {
    let server = TestServer::start().await;
    let senate = cid("senate");
    let commons = cid("commons");
    setup_committee_with_chair(&server, &senate, BOB, "bob", "bob").await;
    setup_committee_with_chair(&server, &commons, CAROL, "carol", "carol").await;

    // 1. Alice convenes across senate::chair and commons::chair.
    let res = server
        .request(Method::POST, conferences_path(), ALICE)
        .json(&CreateConferenceRequest {
            profile: None,
            review: Default::default(),
            topic: "Cross-committee release coordination".into(),
            seats: vec![
                ConferenceSeatInput {
                    target: Locator::on(senate.clone(), Address::Chair),
                },
                ConferenceSeatInput {
                    target: Locator::on(commons.clone(), Address::Chair),
                },
            ],
            linked_threads: vec![],
            from: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let summary: ConferenceSummary = res.json().await.unwrap();
    assert_eq!(summary.state, ConferenceState::Convening);
    assert_eq!(summary.seats.len(), 2);
    assert!(matches!(summary.seats[0].status, SeatStatus::Pending));
    assert!(matches!(summary.seats[1].status, SeatStatus::Pending));

    // Open SSE conference stream as Alice to verify real-time push on quorum.
    let stream_res = server
        .request(Method::GET, &conference_stream_path(&summary.id), ALICE)
        .send()
        .await
        .unwrap();
    assert_eq!(stream_res.status(), StatusCode::OK);
    let mut sse = stream_res.bytes_stream().eventsource();

    // 2. Bob attends as senate::chair -> still Convening.
    let res = server
        .request(Method::POST, &conference_rsvp_path(&summary.id), BOB)
        .json(&ConferenceRsvpAction::Attend {
            target: Some(Locator::on(senate.clone(), Address::Chair)),
            participant: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let after_bob: ConferenceSummary = res.json().await.unwrap();
    assert_eq!(after_bob.state, ConferenceState::Convening);
    assert!(matches!(
        &after_bob.seats[0].status,
        SeatStatus::Seated {
            participant,
            delegated_by: None,
            ephemeral: false,
        } if *participant == person_addr("bob")
    ));

    // 3. Carol delegates an ephemeral commons delegate -> quorum reached, auto InSession.
    let delegate_addr = Address::Senator(path("commons-delegate"));
    let res = server
        .request(Method::POST, &conference_rsvp_path(&summary.id), CAROL)
        .json(&ConferenceRsvpAction::Delegate {
            target: Some(Locator::on(commons.clone(), Address::Chair)),
            senator: delegate_addr.clone(),
            delegated_by: None,
            brief: Some("Represent commons release policy constraints only".into()),
            ephemeral: true,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let after_carol: ConferenceSummary = res.json().await.unwrap();
    assert_eq!(after_carol.state, ConferenceState::InSession);
    assert!(matches!(
        &after_carol.seats[1].status,
        SeatStatus::Seated {
            participant,
            delegated_by: Some(delegator),
            ephemeral: true,
        } if *participant == delegate_addr && *delegator == person_addr("carol")
    ));

    // Confirm SSE delivered the quorum InSession event.
    let mut saw_in_session = false;
    for _ in 0..8 {
        let next = tokio::time::timeout(common::WAIT, sse.next())
            .await
            .expect("SSE timed out")
            .unwrap()
            .unwrap();
        if let Ok(ev) = serde_json::from_str::<Event>(&next.data)
            && ev.body.contains("quorum reached")
            && ev.meta.get(meta::CONFERENCE_STATE) == Some(&json!("in_session"))
        {
            saw_in_session = true;
            break;
        }
    }
    assert!(saw_in_session, "expected SSE InSession transition event");

    // An already-open named stream must honor a subsequent seat change.
    let detail: ConferenceDetail = server
        .request(Method::GET, &conference_path(&summary.id), ALICE)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let after = detail.events.last().unwrap().seq.to_string();
    let stream = server
        .request(Method::GET, &conference_stream_path(&summary.id), CAROL)
        .query(&[("senator", "commons-delegate"), ("after", after.as_str())])
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), StatusCode::OK);
    let mut former = stream.bytes_stream().eventsource();
    assert_eq!(
        former.next().await.unwrap().unwrap().event,
        senate_core::api::SSE_OFFICE
    );

    let replaced = server
        .request(Method::POST, &conference_rsvp_path(&summary.id), CAROL)
        .json(&ConferenceRsvpAction::Attend {
            target: Some(Locator::on(commons, Address::Chair)),
            participant: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(replaced.status(), StatusCode::OK);
    assert!(
        tokio::time::timeout(common::WAIT, former.next())
            .await
            .unwrap()
            .is_none()
    );
    let replay = server
        .request(Method::GET, &conference_events_path(&summary.id), CAROL)
        .query(&[("senator", "commons-delegate")])
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);

    // Verify invite events arrived in senate and commons committee logs.
    let senate_events: EventsPage = server
        .request(Method::GET, &senate_core::api::events_path(&senate), BOB)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        senate_events
            .events
            .iter()
            .any(|e| e.meta.contains_key(meta::CONFERENCE_INVITE))
    );
}

#[tokio::test]
async fn w4_s2_cross_committee_isolation_and_office_key_protection() {
    let server = TestServer::start().await;
    let senate = cid("senate");
    setup_committee_with_chair(&server, &senate, BOB, "bob", "bob").await;

    // Alice convenes with Bob only; Carol is NOT invited.
    let created: ConferenceSummary = server
        .request(Method::POST, conferences_path(), ALICE)
        .json(&CreateConferenceRequest {
            profile: None,
            review: Default::default(),
            topic: "Private budget alignment".into(),
            seats: vec![ConferenceSeatInput {
                target: Locator::on(senate.clone(), Address::Chair),
            }],
            linked_threads: vec![],
            from: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Non-participant Carol is rejected (403) on GET /events /stream /rsvp /adjourn.
    assert_eq!(
        server
            .request(Method::GET, &conference_path(&created.id), CAROL)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        server
            .request(Method::GET, &conference_stream_path(&created.id), CAROL)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        server
            .request(Method::POST, &conference_rsvp_path(&created.id), CAROL)
            .json(&ConferenceRsvpAction::Attend {
                target: None,
                participant: None,
            })
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // A named subscriber must control a seated actor, even if their person
    // already qualifies to read the room as an invitee.
    for (token, actor) in [(CAROL, "carol"), (BOB, "bob-uninvited-agent")] {
        for endpoint in [
            conference_events_path(&created.id),
            conference_stream_path(&created.id),
        ] {
            assert_eq!(
                server
                    .request(Method::GET, &endpoint, token)
                    .query(&[("senator", actor)])
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
    }

    // Non-participant Carol's conference list does not show Alice+Bob's conference.
    let carol_list: ConferenceList = server
        .request(Method::GET, conferences_path(), CAROL)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(carol_list.conferences.is_empty());

    // Conference stream id `conf-*` is hidden from `/v1/me` committees and rejected (403) on `/v1/committees/conf-*/*`.
    let me: Me = server
        .request(Method::GET, "/v1/me", ALICE)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!me.committees.iter().any(senate_core::is_conference_stream));

    let conf_committee = created.id.as_committee_id();
    assert_eq!(
        server
            .request(
                Method::GET,
                &senate_core::api::events_path(&conf_committee),
                ALICE,
            )
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // Senators cannot forge meta.conference_report on normal committee events.
    let forged = NewEvent::new(
        senate.clone(),
        Kind::Note,
        person_addr("alice"),
        "Forged report",
    )
    .with_meta(meta::CONFERENCE_REPORT, json!({"fake": true}));
    assert_eq!(
        server.post_event(ALICE, &forged).await.status(),
        StatusCode::FORBIDDEN
    );

    // Unrelated agent owned by Bob cannot post to conference even after Bob sits.
    server
        .request(Method::POST, &conference_rsvp_path(&created.id), BOB)
        .json(&ConferenceRsvpAction::Attend {
            target: None,
            participant: None,
        })
        .send()
        .await
        .unwrap();
    let res = server
        .request(Method::POST, &conference_events_path(&created.id), BOB)
        .json(&PostConferenceEventRequest {
            from: Address::Senator(path("bob-uninvited-agent")),
            body: "Sneaking in".into(),
            kind: None,
            to: vec![],
            meta: Default::default(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn w4_s3_offline_chair_marked_absent_start_without_absent_and_refresh_on_connect() {
    let store = std::sync::Arc::new(senate_log::MemoryStore::new());
    let server = TestServer::start_configured(store, |config| {
        config
            .roster
            .agents
            .push(common::seated("audit-bot", "carol"));
    })
    .await;
    let senate = cid("senate");
    let audit = cid("audit");
    setup_committee_with_chair(&server, &senate, BOB, "bob", "bob").await;

    // Give `audit` a seated agent chair `audit-bot` that has NO open SSE stream (offline).
    setup_committee_with_chair(&server, &audit, CAROL, "carol", "audit-bot").await;

    let created: ConferenceSummary = server
        .request(Method::POST, conferences_path(), ALICE)
        .json(&CreateConferenceRequest {
            profile: None,
            review: Default::default(),
            topic: "Incident triage without offline seat".into(),
            seats: vec![
                ConferenceSeatInput {
                    target: Locator::on(senate.clone(), Address::Chair),
                },
                ConferenceSeatInput {
                    target: Locator::on(audit.clone(), Address::Chair),
                },
            ],
            linked_threads: vec![],
            from: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created.state, ConferenceState::Convening);
    assert!(matches!(created.seats[0].status, SeatStatus::Pending));
    assert!(matches!(created.seats[1].status, SeatStatus::Absent));

    // Bob attends senate::chair.
    server
        .request(Method::POST, &conference_rsvp_path(&created.id), BOB)
        .json(&ConferenceRsvpAction::Attend {
            target: None,
            participant: None,
        })
        .send()
        .await
        .unwrap();

    // Non-convener Bob cannot bypass Absent via POST /start -> 403.
    assert_eq!(
        server
            .request(Method::POST, &conference_start_path(&created.id), BOB)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // Convener Alice starts early without the Absent audit chair -> InSession.
    let started: ConferenceSummary = server
        .request(Method::POST, &conference_start_path(&created.id), ALICE)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(started.state, ConferenceState::InSession);
    assert!(matches!(started.seats[1].status, SeatStatus::Absent));

    // Now test offline-to-online refresh on a new Convening conference:
    let second: ConferenceSummary = server
        .request(Method::POST, conferences_path(), ALICE)
        .json(&CreateConferenceRequest {
            profile: None,
            review: Default::default(),
            topic: "Follow-up when audit comes online".into(),
            seats: vec![ConferenceSeatInput {
                target: Locator::on(audit.clone(), Address::Chair),
            }],
            linked_threads: vec![],
            from: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(matches!(second.seats[0].status, SeatStatus::Absent));

    // Connect audit-bot's SSE stream on `audit`.
    let audit_stream = server
        .request(Method::GET, &senate_core::api::stream_path(&audit), CAROL)
        .query(&[("senator", "audit-bot")])
        .send()
        .await
        .unwrap();
    let mut stream = common::Sse(Box::pin(audit_stream.bytes_stream().eventsource()));
    stream.invitation(Some(&second.id)).await;
    let refreshed: ConferenceDetail = server
        .request(Method::GET, &conference_path(&second.id), ALICE)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(matches!(
        refreshed.summary.seats[0].status,
        SeatStatus::Pending
    ));
    let _ = name("alice");
}

#[tokio::test]
async fn w4_s4_anti_loop_floor_state_enforces_human_rounds_and_single_agent_hop() {
    let server = TestServer::start().await;
    let senate = cid("senate");
    let commons = cid("commons");
    setup_committee_with_chair(&server, &senate, BOB, "bob", "bob").await;
    setup_committee_with_chair(&server, &commons, CAROL, "carol", "carol").await;

    let conf: ConferenceSummary = server
        .request(Method::POST, conferences_path(), ALICE)
        .json(&CreateConferenceRequest {
            profile: None,
            review: Default::default(),
            topic: "Multi-agent anti-loop verification".into(),
            seats: vec![
                ConferenceSeatInput {
                    target: Locator::on(senate.clone(), Address::Chair),
                },
                ConferenceSeatInput {
                    target: Locator::on(commons.clone(), Address::Chair),
                },
            ],
            linked_threads: vec![],
            from: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let codex = Address::Senator(path("codex-a"));
    let claude = Address::Senator(path("claude-b"));

    server
        .request(Method::POST, &conference_rsvp_path(&conf.id), BOB)
        .json(&ConferenceRsvpAction::Delegate {
            target: Some(Locator::on(senate.clone(), Address::Chair)),
            senator: codex.clone(),
            delegated_by: None,
            brief: Some("Senate view".into()),
            ephemeral: false,
        })
        .send()
        .await
        .unwrap();
    let res: ConferenceSummary = server
        .request(Method::POST, &conference_rsvp_path(&conf.id), CAROL)
        .json(&ConferenceRsvpAction::Delegate {
            target: Some(Locator::on(commons.clone(), Address::Chair)),
            senator: claude.clone(),
            delegated_by: None,
            brief: Some("Commons view".into()),
            ephemeral: false,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(res.state, ConferenceState::InSession);

    // 1. Human post without @mention -> opens round 1, pushes each seated agent once.
    let r1: PostConferenceEventResponse = server
        .request(Method::POST, &conference_events_path(&conf.id), ALICE)
        .json(&PostConferenceEventRequest {
            from: person_addr("alice"),
            body: "Please share both perspectives.".into(),
            kind: None,
            to: vec![],
            meta: Default::default(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r1.floor.round, 1);
    assert_eq!(r1.floor.agent_hops_remaining, 1);
    assert_eq!(r1.push_targets, vec![codex.clone(), claude.clone()]);

    // 2. Agent codex replies WITHOUT @mention -> no pushes.
    let r2: PostConferenceEventResponse = server
        .request(Method::POST, &conference_events_path(&conf.id), BOB)
        .json(&PostConferenceEventRequest {
            from: codex.clone(),
            body: "Here is Senate's input without pinging anyone.".into(),
            kind: None,
            to: vec![],
            meta: Default::default(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(r2.push_targets.is_empty());
    assert_eq!(r2.floor.agent_hops_remaining, 1);

    // 3. Agent codex @mentions un-spoken claude -> consumes single hop (1 -> 0) and pushes claude.
    let r3: PostConferenceEventResponse = server
        .request(Method::POST, &conference_events_path(&conf.id), BOB)
        .json(&PostConferenceEventRequest {
            from: codex.clone(),
            body: "[senator::claude-b] do you concur on the API boundary?".into(),
            kind: None,
            to: vec![],
            meta: Default::default(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r3.push_targets, vec![claude.clone()]);
    assert_eq!(r3.floor.agent_hops_remaining, 0);

    // 4. Agent claude replies & tries to ping codex -> suppressed (agent_hops_remaining == 0).
    let r4: PostConferenceEventResponse = server
        .request(Method::POST, &conference_events_path(&conf.id), CAROL)
        .json(&PostConferenceEventRequest {
            from: claude.clone(),
            body: "[senator::codex-a] let's keep debating forever".into(),
            kind: None,
            to: vec![],
            meta: Default::default(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(r4.push_targets.is_empty());
    assert_eq!(r4.floor.agent_hops_remaining, 0);

    // 5. Human Alice posts with explicit @[senator::codex-a] -> opens round 2, resets hop=1, pushes only codex.
    let r5: PostConferenceEventResponse = server
        .request(Method::POST, &conference_events_path(&conf.id), ALICE)
        .json(&PostConferenceEventRequest {
            from: person_addr("alice"),
            body: "[senator::codex-a] finalize the checklist please.".into(),
            kind: None,
            to: vec![],
            meta: Default::default(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r5.floor.round, 2);
    assert_eq!(r5.floor.agent_hops_remaining, 1);
    assert!(r5.floor.spoken.is_empty());
    assert_eq!(r5.push_targets, vec![codex]);
}

#[tokio::test]
async fn w4_s5_adjourn_locks_room_writes_back_committees_and_linked_threads_and_marks_ephemeral() {
    let server = TestServer::start().await;
    let senate = cid("senate");
    let commons = cid("commons");
    let senate_root = setup_committee_with_chair(&server, &senate, BOB, "bob", "bob").await;
    let commons_root = setup_committee_with_chair(&server, &commons, CAROL, "carol", "carol").await;

    let conf: ConferenceSummary = server
        .request(Method::POST, conferences_path(), ALICE)
        .json(&CreateConferenceRequest {
            profile: None,
            review: Default::default(),
            topic: "Cross-committee API freeze".into(),
            seats: vec![
                ConferenceSeatInput {
                    target: Locator::on(senate.clone(), Address::Chair),
                },
                ConferenceSeatInput {
                    target: Locator::on(commons.clone(), Address::Chair),
                },
            ],
            linked_threads: vec![
                LinkedThread {
                    committee: senate.clone(),
                    root: senate_root,
                },
                LinkedThread {
                    committee: commons.clone(),
                    root: commons_root,
                },
            ],
            from: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Bob attends, Carol delegates an ephemeral agent.
    server
        .request(Method::POST, &conference_rsvp_path(&conf.id), BOB)
        .json(&ConferenceRsvpAction::Attend {
            target: Some(Locator::on(senate.clone(), Address::Chair)),
            participant: None,
        })
        .send()
        .await
        .unwrap();
    let eph = Address::Senator(path("commons-ephemeral"));
    server
        .request(Method::POST, &conference_rsvp_path(&conf.id), CAROL)
        .json(&ConferenceRsvpAction::Delegate {
            target: Some(Locator::on(commons.clone(), Address::Chair)),
            senator: eph.clone(),
            delegated_by: None,
            brief: Some("Carry commons freeze signoff".into()),
            ephemeral: true,
        })
        .send()
        .await
        .unwrap();

    // Adjourn & publish structured report.
    let res = server
        .request(Method::POST, &conference_adjourn_path(&conf.id), ALICE)
        .json(&AdjournConferenceRequest {
            decision: Default::default(),
            summary: "Approved unified v2 schema and rollout gate.".into(),
            decisions: vec!["Freeze wire types by Friday".into()],
            action_items: vec![ConferenceActionItem {
                description: "Publish migration guide".into(),
                owner: Some(person_addr("bob")),
                committee: Some(senate.clone()),
            }],
            from: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let adjourned: ConferenceSummary = res.json().await.unwrap();
    assert_eq!(adjourned.state, ConferenceState::Adjourned);
    assert!(adjourned.adjourned_at.is_some());
    assert!(adjourned.report.is_some());

    // Subsequent posts after adjournment must fail with 409 Conflict (read-only lock).
    let post_after = server
        .request(Method::POST, &conference_events_path(&conf.id), ALICE)
        .json(&PostConferenceEventRequest {
            from: person_addr("alice"),
            body: "One more thing...".into(),
            kind: None,
            to: vec![],
            meta: Default::default(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(post_after.status(), StatusCode::CONFLICT);

    // Check committee log & linked thread write-back in both committees.
    for (committee, root) in [(&senate, senate_root), (&commons, commons_root)] {
        let page: EventsPage = server
            .request(
                Method::GET,
                &senate_core::api::events_path(committee),
                ALICE,
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let reports: Vec<&Event> = page
            .events
            .iter()
            .filter(|e| e.meta.contains_key(meta::CONFERENCE_REPORT))
            .collect();
        // Expect committee-level report note AND linked-thread report note.
        assert!(
            reports.iter().any(|e| e.thread.is_none()),
            "expected committee report on {committee}"
        );
        assert!(
            reports.iter().any(|e| e.thread == Some(root)),
            "expected linked-thread report on {committee} thread {root}"
        );
        let payload: ConferenceReportPayload =
            serde_json::from_value(reports[0].meta[meta::CONFERENCE_REPORT].clone()).unwrap();
        assert_eq!(payload.ephemeral_delegates, vec![eph.clone()]);
        assert_eq!(
            payload.report.summary,
            "Approved unified v2 schema and rollout gate."
        );
    }
}

#[tokio::test]
async fn review_tracks_positions_escalates_only_missing_seats_and_indexes_the_decision() {
    use senate_core::api::MemoryResults;
    use senate_core::conference::{Stance, conference_escalate_path, conference_signoff_path};
    use senate_log::{LogStore, MemoryStore};
    let store = std::sync::Arc::new(MemoryStore::new());
    let server = TestServer::start_with(store.clone(), None).await;
    let origin = cid("architecture");
    let peer = cid("runtime");
    setup_committee_with_chair(&server, &origin, ALICE, "alice", "alice").await;
    setup_committee_with_chair(&server, &peer, BOB, "bob", "bob").await;
    let created: ConferenceSummary = server
        .request(Method::POST, conferences_path(), ALICE)
        .json(
            &json!({"topic":"Codec RFC", "origin":origin, "sla_secs":0, "seats":[
            {"target":"architecture::chair"}, {"target":"runtime::chair"},
            {"target":"senator::carol"}, {"target":"senator::alice"}]}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = &created.id;
    assert_eq!(created.deadline, Some(created.created_at));
    assert!(created.signoffs.iter().all(|r| r.overdue));

    let sign = |token, args| {
        server
            .request(Method::POST, &conference_signoff_path(id), token)
            .json(&args)
            .send()
    };
    assert_eq!(
        sign(ALICE, json!({"stance":"approve"}))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        sign(BOB, json!({"stance":"concern","note":"  "}))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        sign(
            BOB,
            json!({"target":"architecture::chair","stance":"approve"})
        )
        .await
        .unwrap()
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        sign(BOB, json!({"from":"senator::alice","stance":"approve"}))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    sign(
        ALICE,
        json!({"target":"architecture::chair","stance":"approve"}),
    )
    .await
    .unwrap()
    .error_for_status()
    .unwrap();
    sign(
        BOB,
        json!({"stance":"concern","note":"old readers need v1"}),
    )
    .await
    .unwrap()
    .error_for_status()
    .unwrap();
    sign(CAROL, json!({"stance":"abstain"}))
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let changed: ConferenceSummary = sign(BOB, json!({"stance":"approve","note":"v1 retained"}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(changed.seats[1].signoffs.len(), 2);
    assert_eq!(changed.seats[1].signoffs[0].stance, Stance::Concern);
    assert_eq!(
        changed.signoffs[1].current.as_ref().unwrap().by,
        person_addr("bob")
    );
    assert_eq!(
        changed.signoffs[1].current.as_ref().unwrap().stance,
        Stance::Approve
    );
    let list: ConferenceList = server
        .request(Method::GET, conferences_path(), CAROL)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list.conferences[0].signoffs, changed.signoffs);
    assert_eq!(changed.signoffs.iter().filter(|r| r.overdue).count(), 1);
    for token in [BOB, ALICE, ALICE] {
        let res = server
            .request(Method::POST, &conference_escalate_path(id), token)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            if token == BOB {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::OK
            }
        );
    }
    let close = |token| {
        server.request(Method::POST,&conference_adjourn_path(id),token)
        .json(&json!({"summary":"Review finished", "record_decision":true, "decision_summary":"Keep wire v1"})).send()
    };
    assert_eq!(close(BOB).await.unwrap().status(), StatusCode::FORBIDDEN);
    let final_state: ConferenceSummary = close(ALICE)
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(final_state.signoffs.iter().all(|r| !r.overdue));
    assert_eq!(close(ALICE).await.unwrap().status(), StatusCode::CONFLICT);
    assert_eq!(
        sign(BOB, json!({"stance":"abstain"}))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );

    let events: EventsPage = server
        .request(Method::GET, &senate_core::api::events_path(&origin), ALICE)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let notices: Vec<_> = events
        .events
        .iter()
        .filter(|e| e.body.contains("Sign-off overdue"))
        .collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].to, [person_addr("alice")]);
    let decision = events
        .events
        .iter()
        .find(|e| e.kind == Kind::Decision)
        .unwrap();
    assert_eq!(decision.meta[meta::CONFERENCE_ID], json!(id));
    assert_eq!(
        decision.meta["conference_decision"]["summary"],
        "Keep wire v1"
    );
    assert!(decision.body.contains("No response"));
    let memory: MemoryResults = server
        .request(Method::GET, &senate_core::api::memory_path(&origin), ALICE)
        .query(&[("q", id.as_str())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(memory.points.len(), 1);
    assert_eq!(memory.points[0].point.refs, [decision.seq]);
    let reference = final_state.decision_record.unwrap();
    assert_eq!(reference.committee, origin);
    assert_eq!(reference.record_seq, decision.seq);
    assert_eq!(reference.memory_seq, memory.points[0].point.seq);

    // Simulate a restart after both log writes but before clearing the saved publications.
    // Existing event IDs and local references must survive the subsequent retry.
    let key = format!("conference:{id}");
    let mut persisted = store.registry_value(&key).await.unwrap().unwrap();
    let entry: NewEvent = serde_json::from_value(json!(decision)).unwrap();
    persisted["publications"] = json!([entry]);
    persisted["decision_record"] = serde_json::Value::Null;
    store.put_registry(&key, Some(persisted)).await.unwrap();
    let before = store.head(&origin).await.unwrap();
    let replayed: ConferenceSummary = close(ALICE)
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(replayed.decision_record, Some(reference));
    assert_eq!(store.head(&origin).await.unwrap(), before);
    assert_eq!(close(ALICE).await.unwrap().status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn decision_opt_in_and_agent_authority_are_independent_of_attendance() {
    use senate_core::api::MemoryResults;
    let server = TestServer::start().await;
    let origin = cid("governance");
    setup_committee_with_chair(&server, &origin, ALICE, "alice", "alice").await;
    for publish in [false, true] {
        let body = json!({"topic":"Agent review", "origin":origin, "from":"senator::reviewer", "seats":[{"target":"senator::bob"}]});
        let room: ConferenceSummary = server
            .request(Method::POST, conferences_path(), ALICE)
            .json(&body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(!room.signoffs[0].overdue);
        let closed: ConferenceSummary = server.request(Method::POST,&conference_adjourn_path(&room.id),ALICE)
            .json(&json!({"summary":"Keep wire compatibility", "record_decision":publish, "from":"senator::reviewer"}))
            .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        assert_eq!(closed.decision_record.is_some(), publish);
        let hits: MemoryResults = server
            .request(Method::GET, &senate_core::api::memory_path(&origin), ALICE)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(hits.points.len(), usize::from(publish));
        if publish {
            let log: EventsPage = server
                .request(Method::GET, &senate_core::api::events_path(&origin), ALICE)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let entry = log
                .events
                .iter()
                .find(|e| hits.points[0].point.refs.contains(&e.seq))
                .unwrap();
            assert_eq!(entry.from, person_addr("reviewer"));
            assert_eq!(entry.kind, Kind::Note);
            assert_eq!(entry.meta[meta::PROPOSAL], senate_core::PROPOSAL_DECISION);
            assert_eq!(
                entry.meta[meta::CONFERENCE_DECISION]["source"],
                format!("senate://conference/{}", room.id)
            );
            assert!(log.events.iter().all(|e| e.kind != Kind::Decision));
        }
    }
}

#[tokio::test]
async fn only_timely_unanimous_conference_approval_closes_and_indexes_the_review() {
    use senate_core::conference::conference_signoff_path;

    let server = TestServer::start().await;
    let origin = cid("architecture");
    let peer = cid("runtime");
    setup_committee_with_chair(&server, &origin, ALICE, "alice", "alice").await;
    setup_committee_with_chair(&server, &peer, BOB, "bob", "bob").await;
    for sla in [0, 600] {
        let created: ConferenceSummary = server
            .request(Method::POST, conferences_path(), ALICE)
            .json(&json!({
                "topic": "Codec RFC", "origin": origin, "profile": "sol", "sla_secs": sla,
                "seats": [{"target": "senator::alice"}, {"target": "runtime::chair"}],
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let id = &created.id;
        assert_eq!(created.profile.as_deref(), Some("sol"));
        let sign = |token, stance, note| {
            let request = server
                .request(Method::POST, &conference_signoff_path(id), token)
                .json(&json!({"stance": stance, "note": note}));
            async move {
                request
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json::<ConferenceSummary>()
                    .await
                    .unwrap()
            }
        };
        sign(ALICE, "approve", "Use the v2 codec").await;
        let pending = sign(BOB, "approve", "Agreed").await;
        assert_eq!(pending.state, ConferenceState::Convening);
        // A pre-RSVP sign-off may count once its author takes the seat.
        sign(BOB, "concern", "Keep legacy reads").await;
        let seated: ConferenceSummary = server
            .request(Method::POST, &conference_rsvp_path(id), BOB)
            .json(&json!({"action": "attend"}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(seated.state, ConferenceState::InSession);
        assert!(seated.needs_attention);

        let abstained = sign(BOB, "abstain", "").await;
        assert_eq!(abstained.state, ConferenceState::InSession);
        assert_eq!(abstained.needs_attention, sla == 0);
        let result = sign(BOB, "approve", "Legacy reads retained").await;
        assert_eq!(result.profile.as_deref(), Some("sol"));
        if sla == 0 {
            assert_eq!(result.state, ConferenceState::InSession);
            assert!(result.needs_attention);
            assert!(result.decision_record.is_none());
            continue;
        }
        assert_eq!(result.state, ConferenceState::Adjourned);
        assert!(!result.needs_attention);
        let reference = result.decision_record.unwrap();
        assert_eq!(reference.committee, origin);
        let report = result.report.unwrap();
        assert!(report.summary.contains("Codec RFC"));
        assert_eq!(report.decisions.len(), 2);
        assert!(
            report
                .decisions
                .iter()
                .any(|note| note.contains("Legacy reads retained"))
        );

        let page = |committee: &CommitteeId| {
            server
                .request(
                    Method::GET,
                    &senate_core::api::events_path(committee),
                    ALICE,
                )
                .send()
        };
        let peer_events: EventsPage = page(&peer).await.unwrap().json().await.unwrap();
        let invite = peer_events
            .events
            .iter()
            .find(|event| {
                event.meta.get(meta::CONFERENCE_ID) == Some(&json!(id))
                    && event.meta.contains_key(meta::CONFERENCE_INVITE)
            })
            .unwrap();
        assert_eq!(invite.meta[meta::CONFERENCE_INVITE]["profile"], "sol");
        let report_event = peer_events
            .events
            .iter()
            .find(|event| {
                event.meta.get(meta::CONFERENCE_ID) == Some(&json!(id))
                    && event.meta.contains_key(meta::CONFERENCE_REPORT)
            })
            .unwrap();
        assert_eq!(report_event.to, vec![person_addr("bob")]);
        assert!(report_event.body.contains("Legacy reads retained"));
        let origin_events: EventsPage = page(&origin).await.unwrap().json().await.unwrap();
        assert!(
            origin_events
                .events
                .iter()
                .any(|event| { event.seq == reference.record_seq && event.kind == Kind::Decision })
        );
        assert!(origin_events.events.iter().any(|event| {
            event.seq == reference.memory_seq && event.meta.contains_key(meta::MEMORY)
        }));
    }
}

/// The reported room: two agents of one person, each holding a chair seat,
/// and no person speaking. The floor counts `to` as a mention, so the first
/// addressed post spends round 0's single hop; every later post addressed
/// to the peer is stored with no push target, because only a person's
/// post opens a round. The room's events route serves an attendee only the
/// events after a seq, refuses a non-attendee, and replays after adjourning.
#[tokio::test]
async fn agent_only_room_spends_its_one_hop_and_reads_incrementally() {
    let server = TestServer::start().await;
    let senate = cid("senate");
    let commons = cid("commons");
    setup_committee_with_chair(&server, &senate, BOB, "bob", "bob").await;
    setup_committee_with_chair(&server, &commons, BOB, "bob", "bob").await;
    let conf: ConferenceSummary = server
        .request(Method::POST, conferences_path(), ALICE)
        .json(&CreateConferenceRequest {
            profile: None,
            review: Default::default(),
            topic: "Joint report".into(),
            seats: vec![
                ConferenceSeatInput {
                    target: Locator::on(senate.clone(), Address::Chair),
                },
                ConferenceSeatInput {
                    target: Locator::on(commons.clone(), Address::Chair),
                },
            ],
            linked_threads: vec![],
            from: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let chair_a = Address::Senator(path("chair-a"));
    let chair_b = Address::Senator(path("chair-b"));
    for (committee, agent) in [(&senate, &chair_a), (&commons, &chair_b)] {
        let res = server
            .request(Method::POST, &conference_rsvp_path(&conf.id), BOB)
            .json(&ConferenceRsvpAction::Delegate {
                target: Some(Locator::on(committee.clone(), Address::Chair)),
                senator: agent.clone(),
                delegated_by: None,
                brief: None,
                ephemeral: false,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }
    let post = |from: &Address, to: &Address, body: &str| {
        server
            .request(Method::POST, &conference_events_path(&conf.id), BOB)
            .json(&PostConferenceEventRequest {
                from: from.clone(),
                body: body.into(),
                kind: None,
                to: vec![to.clone()],
                meta: Default::default(),
            })
            .send()
    };
    let r1: PostConferenceEventResponse = post(&chair_a, &chair_b, "Draft v1 is up")
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r1.push_targets, vec![chair_b.clone()]);
    assert_eq!((r1.floor.round, r1.floor.agent_hops_remaining), (0, 0));
    let mut stored = vec![r1.event.clone()];
    for (from, to) in [
        (&chair_b, &chair_a),
        (&chair_a, &chair_b),
        (&chair_b, &chair_a),
    ] {
        let r: PostConferenceEventResponse =
            post(from, to, "Reply").await.unwrap().json().await.unwrap();
        assert!(r.push_targets.is_empty(), "{:?}", r.push_targets);
        assert_eq!(
            r.event.meta[senate_core::conference::PUSH_TARGETS],
            json!([])
        );
        assert_eq!((r.floor.round, r.floor.agent_hops_remaining), (0, 0));
        stored.push(r.event);
    }

    // Incremental read: only what came after the seq the reader has.
    let read = |token: &'static str, senator: &'static str, after: Seq| {
        server
            .request(Method::GET, &conference_events_path(&conf.id), token)
            .query(&[("senator", senator), ("after", &after.0.to_string())])
            .send()
    };
    let page: EventsPage = read(BOB, "chair-a", stored[1].seq)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let seqs: Vec<_> = page.events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, vec![stored[2].seq, stored[3].seq]);
    // A non-attendee is refused the room either way.
    for res in [
        read(CAROL, "carol", Seq::ZERO).await.unwrap(),
        server
            .request(Method::GET, &conference_path(&conf.id), CAROL)
            .send()
            .await
            .unwrap(),
    ] {
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }
    // The person behind the seats reads the detail, not the seat's route.
    assert_eq!(
        read(BOB, "bob", Seq::ZERO).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        server
            .request(Method::GET, &conference_path(&conf.id), BOB)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Adjourned: read-only, and an attendee still replays from a seq.
    let res = server
        .request(Method::POST, &conference_adjourn_path(&conf.id), ALICE)
        .json(&AdjournConferenceRequest {
            decision: Default::default(),
            summary: "Report agreed".into(),
            decisions: vec![],
            action_items: vec![],
            from: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        post(&chair_a, &chair_b, "Too late").await.unwrap().status(),
        StatusCode::CONFLICT
    );
    let page: EventsPage = read(BOB, "chair-b", stored[2].seq)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page.events[0].seq, stored[3].seq);
    assert!(
        page.events[1..]
            .iter()
            .any(|e| e.body.contains("Report agreed"))
    );
}

/// Alice runs two agents, chairs of `alpha` and `beta`, invited to one
/// conference. Returns it with the alpha and beta chair seats.
async fn two_chairs_of_one_person(server: &TestServer) -> (ConferenceSummary, Locator, Locator) {
    let mut seats = Vec::new();
    for (committee, chair) in [("alpha", "chair-a"), ("beta", "chair-b")] {
        let committee = cid(committee);
        let first = NewEvent::new(
            committee.clone(),
            Kind::Note,
            Address::Senator(path(chair)),
            format!("{chair} takes its seat"),
        );
        assert_eq!(
            server.post_event(ALICE, &first).await.status(),
            StatusCode::OK
        );
        let res = server
            .request(
                Method::PUT,
                &senate_core::api::chair_path(&committee),
                ALICE,
            )
            .json(&senate_core::api::SetChair {
                senator: path(chair),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        seats.push(Locator::on(committee, Address::Chair));
    }
    let created: ConferenceSummary = server
        .request(Method::POST, conferences_path(), ALICE)
        .json(&CreateConferenceRequest {
            profile: None,
            review: Default::default(),
            topic: "Two chairs, one person".into(),
            seats: seats
                .iter()
                .map(|target| ConferenceSeatInput {
                    target: target.clone(),
                })
                .collect(),
            linked_threads: vec![],
            from: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    (created, seats[0].clone(), seats[1].clone())
}

fn participant_of(summary: &ConferenceSummary, target: &Locator) -> Option<Address> {
    match &summary.seats.iter().find(|s| &s.target == target)?.status {
        SeatStatus::Seated { participant, .. } => Some(participant.clone()),
        _ => None,
    }
}

/// The incident's order (conf-01ma4srz9e8spyn9fgx6s8nw89) against the
/// server alone. With the explicit target the daemon now resolves, each
/// chair keeps its own seat. Without one, SINS 0.2.0 still gives the first
/// seat the person can reach: this pins that upstream gap, which the daemon
/// works around. Once SINS resolves only an unambiguous seat, this half
/// fails on purpose; then the daemon's resolution can be revisited.
async fn attend_as(
    server: &TestServer,
    id: &senate_core::conference::ConferenceId,
    target: Option<&Locator>,
    who: &str,
) -> ConferenceSummary {
    server
        .request(Method::POST, &conference_rsvp_path(id), ALICE)
        .json(&ConferenceRsvpAction::Attend {
            target: target.cloned(),
            participant: Some(Address::Senator(path(who))),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn second_chair_of_one_person_keeps_to_its_seat_only_with_a_target() {
    let chair_a = Some(Address::Senator(path("chair-a")));
    let chair_b = Some(Address::Senator(path("chair-b")));

    let server = TestServer::start().await;
    let (conf, alpha, beta) = two_chairs_of_one_person(&server).await;
    attend_as(&server, &conf.id, Some(&alpha), "chair-a").await;
    let after = attend_as(&server, &conf.id, Some(&beta), "chair-b").await;
    assert_eq!(participant_of(&after, &alpha), chair_a);
    assert_eq!(participant_of(&after, &beta), chair_b);
    assert_eq!(after.state, ConferenceState::InSession);

    let server = TestServer::start().await;
    let (conf, alpha, beta) = two_chairs_of_one_person(&server).await;
    attend_as(&server, &conf.id, Some(&alpha), "chair-a").await;
    let after = attend_as(&server, &conf.id, None, "chair-b").await;
    assert_eq!(participant_of(&after, &alpha), chair_b, "SINS upstream gap");
    assert_eq!(participant_of(&after, &beta), None);
}

#[tokio::test]
async fn keyed_route_replays_and_refuses_changed_content_and_private_callers() {
    use senate_core::api::{self, SetCommitteeVisibility};
    use senate_core::conference::{KeyedConference, KeyedOutcome};
    let server = TestServer::start().await;
    let seat = cid("senate");
    setup_committee_with_chair(&server, &seat, BOB, "bob", "bob").await;
    let route = "/v1/conferences/by-key/df4b3d30-2350-4f96-ad29-60ea31b87068";
    let body = json!({"topic":"review","seats":[{"target":"senate::chair"}]});
    let create = || server.request(Method::PUT, route, ALICE).json(&body);
    let first = create().send().await.unwrap();
    assert_eq!(first.status(), StatusCode::CREATED);
    let first: KeyedConference = first.json().await.unwrap();
    assert_eq!(first.outcome, KeyedOutcome::Created);
    let again = create().send().await.unwrap();
    assert_eq!(again.status(), StatusCode::OK);
    let again: KeyedConference = again.json().await.unwrap();
    assert_eq!(again.outcome, KeyedOutcome::Replayed);
    assert_eq!(first.summary.id, again.summary.id);
    let mut changed = body.clone();
    changed["topic"] = json!("different");
    let conflict = server
        .request(Method::PUT, route, ALICE)
        .json(&changed)
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let message = conflict.text().await.unwrap();
    assert!(!message.contains(first.summary.id.as_str()) && !message.contains("review"));
    let private = cid("private");
    server
        .request(
            Method::PUT,
            &api::committee_visibility_path(&private),
            ALICE,
        )
        .json(&SetCommitteeVisibility {
            private: true,
            members: None,
            id: senate_core::EventId::new(),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        create()
            .header(api::CALLER_COMMITTEE_HEADER, private.as_str())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let mut private_body = body.clone();
    private_body["origin"] = json!(private);
    assert_eq!(
        server
            .request(Method::PUT, route, ALICE)
            .json(&private_body)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
}
