//! Server-owned deterministic lifecycle maintenance without any Built-in session:
//! closing open questions to unseated local seats or removed child seats
//! (`meta::SEAT_REMOVED`), startup catch-up over legacy logs, and deterministic
//! hold notices for non-question messages to an offline child Senate
//! (`meta::CHILD_OFFLINE`) while preserving `Kind::Question` on the docket.

#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::Arc;

use chrono::{Duration, Utc};
use common::*;
use reqwest::{Method, StatusCode};
use senate_core::api::{self, AppendResponse, ChildSeat, ChildSeats, SetAlias};
use senate_core::{
    Address, Awaiting, ChildSenate, CommitteeSeatAction, CommitteeSeatChange, Event, EventId, Kind,
    Locale, NewEvent, PresenceState, Seq, meta,
};
use senate_log::{LogStore, MemoryStore, SqliteStore};
use senate_server::{Server, ServerConfig};
use serde_json::json;

const SESSION_AGENT: &str = "claude-worker-1";

async fn start_zero_builtin(
    store: Arc<dyn LogStore>,
    configure: impl FnOnce(&mut ServerConfig),
) -> TestServer {
    let mut config = ServerConfig::new(roster(), tokens());
    config.locale = Locale::En;
    config.roster.speaker = Some("senator::alice".parse().unwrap());
    config.roster.agents.push(seated(SESSION_AGENT, "bob"));
    config.watchdog.enabled = false;
    configure(&mut config);
    let running = Server::builder(config, store)
        .with_administration(sins::Administration::ServicesAndGovernance)
        .built_in_session(None)
        .start()
        .await
        .unwrap();
    TestServer {
        running,
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
    }
}

async fn post_ok(server: &TestServer, token: &str, event: &NewEvent) -> Event {
    let resp = server.post_event(token, event).await;
    let status = resp.status();
    let text = resp.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{text}");
    serde_json::from_str::<AppendResponse>(&text).unwrap().event
}

#[tokio::test]
async fn unseating_an_agent_closes_open_questions_without_builtin_and_preserves_alias() {
    let store = Arc::new(MemoryStore::new());
    let server = start_zero_builtin(store, |_| {}).await;
    let c = committee();

    server
        .running
        .admin()
        .expect("test host administration")
        .set_committee_seat(
            &c,
            CommitteeSeatChange {
                senator: path(SESSION_AGENT),
                action: CommitteeSeatAction::Join,
                by: name("bob"),
            },
            EventId::new(),
            false,
        )
        .await
        .unwrap();
    let alias_resp = server
        .request(Method::PUT, &format!("/v1/aliases/{SESSION_AGENT}"), BOB)
        .json(&SetAlias {
            alias: path("copilot"),
            committee: Some(c.clone()),
            initial: false,
            acted_by: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(alias_resp.status(), StatusCode::OK);

    let q_agent = post_ok(
        &server,
        ALICE,
        &NewEvent::new(
            c.clone(),
            Kind::Question,
            person_addr("alice"),
            "Retry limit?",
        )
        .to(Address::senator(&path(SESSION_AGENT))),
    )
    .await;
    let q_person = post_ok(
        &server,
        ALICE,
        &NewEvent::new(
            c.clone(),
            Kind::Question,
            person_addr("alice"),
            "Ship today?",
        )
        .to(person_addr("bob")),
    )
    .await;

    let unseat_resp = server
        .request(Method::PUT, &api::committee_seat_path(&c), BOB)
        .json(&json!({
            "senator": SESSION_AGENT,
            "action": "unseat",
            "id": EventId::new()
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(unseat_resp.status(), StatusCode::OK);

    let events = server
        .running
        .admin()
        .expect("test host administration")
        .read(&c, Seq::ZERO, 100)
        .await
        .unwrap();
    let notes: Vec<&Event> = events
        .iter()
        .filter(|e| e.meta.contains_key(meta::SEAT_REMOVED))
        .collect();
    assert_eq!(notes.len(), 1, "{notes:#?}");
    assert_eq!(notes[0].from, Address::Speaker);
    assert_eq!(notes[0].thread, Some(q_agent.seq));
    assert_eq!(notes[0].to, vec![person_addr("alice")]);
    assert_eq!(
        notes[0].meta.get(meta::SEAT_REMOVED),
        Some(&json!(format!("[senator::{SESSION_AGENT}]")))
    );
    assert!(
        notes[0].body.contains("[senator::copilot]"),
        "expected alias before removal in body: {}",
        notes[0].body
    );

    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .close_gone_seat_questions(&c)
            .await
            .unwrap(),
        0
    );

    let brief = server
        .running
        .admin()
        .expect("test host administration")
        .brief(&c)
        .await
        .unwrap();
    assert!(
        !brief.open_questions.iter().any(|q| q.seq == q_agent.seq),
        "unseated agent question closed in brief"
    );
    assert!(
        brief.open_questions.iter().any(|q| q.seq == q_person.seq),
        "human person question remains open"
    );

    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn child_seat_declaration_and_offline_child_hold_work_without_builtin() {
    let store = Arc::new(MemoryStore::new());
    let server = start_zero_builtin(store, |_| {}).await;
    let c = committee();

    let child = ChildSenate::new(name("north-desk"), path("bob"));
    server
        .running
        .admin()
        .expect("test host administration")
        .register_child(child)
        .await
        .unwrap();
    server
        .running
        .admin()
        .expect("test host administration")
        .set_child_seats(
            &name("north-desk"),
            vec![ChildSeat {
                committee: c.clone(),
                senator: path("codex"),
                alias: None,
                dir: None,
                branch: None,
                duty: None,
                presence: PresenceState::Online,
                paused: false,
            }],
        )
        .await
        .unwrap();

    let q_child_seat = post_ok(
        &server,
        ALICE,
        &NewEvent::new(
            c.clone(),
            Kind::Question,
            person_addr("alice"),
            "How to deploy?",
        )
        .with_meta(
            meta::INTENDED,
            json!(format!("north-desk::{c}::senator::codex")),
        ),
    )
    .await;

    let declare_resp = server
        .request(Method::PUT, "/v1/children/north-desk/seats", BOB)
        .json(&ChildSeats { seats: Vec::new() })
        .send()
        .await
        .unwrap();
    assert_eq!(declare_resp.status(), StatusCode::OK);

    let events = server
        .running
        .admin()
        .expect("test host administration")
        .read(&c, Seq::ZERO, 100)
        .await
        .unwrap();
    let seat_notes: Vec<&Event> = events
        .iter()
        .filter(|e| e.thread == Some(q_child_seat.seq) && e.meta.contains_key(meta::SEAT_REMOVED))
        .collect();
    assert_eq!(seat_notes.len(), 1);
    assert!(seat_notes[0].body.contains("no longer on this committee"));

    let mut offline = ChildSenate::new(name("south-desk"), path("bob"));
    offline.last_seen = Some(Utc::now() - Duration::minutes(10));
    server
        .running
        .admin()
        .expect("test host administration")
        .register_child(offline)
        .await
        .unwrap();

    let south_desk = Address::child(name("south-desk"), c.clone());
    let req = post_ok(
        &server,
        ALICE,
        &NewEvent::new(
            c.clone(),
            Kind::Request,
            person_addr("alice"),
            "Run migration",
        )
        .to(south_desk.clone()),
    )
    .await;
    let q_offline = post_ok(
        &server,
        ALICE,
        &NewEvent::new(
            c.clone(),
            Kind::Question,
            person_addr("alice"),
            "Is migration safe?",
        )
        .to(south_desk),
    )
    .await;

    let events = server
        .running
        .admin()
        .expect("test host administration")
        .read(&c, Seq::ZERO, 100)
        .await
        .unwrap();
    let req_hold: Vec<&Event> = events
        .iter()
        .filter(|e| e.thread == Some(req.seq) && e.meta.contains_key(meta::CHILD_OFFLINE))
        .collect();
    assert_eq!(req_hold.len(), 1);
    assert_eq!(req_hold[0].kind, Kind::Note);
    assert_eq!(req_hold[0].meta[meta::CHILD_OFFLINE], json!("south-desk"));

    assert!(
        !events
            .iter()
            .any(|e| e.thread == Some(q_offline.seq) && e.meta.contains_key(meta::CHILD_OFFLINE))
    );
    let docket = server
        .running
        .admin()
        .expect("test host administration")
        .docket(&c)
        .await
        .unwrap();
    assert!(docket.items.iter().any(|item| {
        item.event.seq == q_offline.seq
            && matches!(&item.awaiting, Awaiting::ChildOffline { child } if child.as_str() == "south-desk")
    }));

    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn startup_catchup_closes_legacy_open_questions_to_unseated_agents() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.db");
    let c = committee();

    let store = Arc::new(SqliteStore::open(&db).await.unwrap());
    let q = store
        .append(
            NewEvent::new(
                c.clone(),
                Kind::Question,
                person_addr("alice"),
                "Legacy question?",
            )
            .to(Address::senator(&path(SESSION_AGENT))),
        )
        .await
        .unwrap()
        .event;
    let unseat = CommitteeSeatChange {
        senator: path(SESSION_AGENT),
        action: CommitteeSeatAction::Unseat,
        by: name("bob"),
    };
    store
        .append(unseat.event(c.clone(), EventId::new()))
        .await
        .unwrap();
    drop(store);

    let store = Arc::new(SqliteStore::open(&db).await.unwrap());
    let server = start_zero_builtin(store, |_| {}).await;
    let events = server
        .running
        .admin()
        .expect("test host administration")
        .read(&c, Seq::ZERO, 100)
        .await
        .unwrap();
    assert!(
        events
            .iter()
            .any(|e| { e.thread == Some(q.seq) && e.meta.contains_key(meta::SEAT_REMOVED) })
    );
    server.running.shutdown().await.unwrap();
}
