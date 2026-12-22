#![allow(clippy::unwrap_used)]
#[path = "support/common.rs"]
mod common;

use common::*;
use reqwest::{Method, StatusCode};
use senate_core::{
    Address, Event, ExecutionAuthPayload, Kind, NewEvent, Seq, TriagePayload, TriageVerdict,
    api::AppendResponse, meta,
};
use senate_core::{
    CommitteeSeatAction, EventId, StatusPayload, StatusState,
    api::{SetCommitteeSeat, committee_seat_path},
};
use senate_log::{LogStore, MemoryStore};
use serde_json::{Value, json};
use std::sync::Arc;

async fn start(store: Arc<MemoryStore>) -> TestServer {
    let s = TestServer::start_configured(store, |c| {
        c.roster.speaker = Some("senator::alice".parse().unwrap());
        c.roster.agents = ["lead", "existing", "fresh"]
            .map(|a| seated(a, "alice"))
            .into();
    })
    .await;
    for a in ["lead", "existing"] {
        assert!(s.heartbeat(ALICE, a).await.status().is_success());
    }
    s
}

async fn post(s: &TestServer, e: &NewEvent) -> AppendResponse {
    let response = s.post_event(ALICE, e).await;
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{text}");
    serde_json::from_str(&text).unwrap()
}
fn command(seq: Seq, from: Address, op: Value) -> NewEvent {
    NewEvent::new(committee(), Kind::Status, from, "")
        .in_thread(seq)
        .with_meta("thread_operation", op)
}
fn approval(seq: Seq) -> NewEvent {
    command(
        seq,
        person_addr("alice"),
        json!({"action":"authorize","refuse":false}),
    )
}
fn assign(seq: Seq, worker: &str, body: &str) -> NewEvent {
    command(
        seq,
        agent_addr("lead"),
        json!({"action":"delegate","worker":worker,"body":body}),
    )
}
async fn parent(s: &TestServer) -> Event {
    let request = NewEvent::new(
        committee(),
        Kind::Request,
        agent_addr("requester"),
        "split and test",
    )
    .to(agent_addr("lead"));
    let r = s.post_event(BOB, &request).await;
    let root = r.json::<AppendResponse>().await.unwrap().event;
    parked(s, &root).await;
    root
}
async fn parked(s: &TestServer, root: &Event) {
    assert!(ExecutionAuthPayload::of(root).is_none());
    let thread = s
        .running
        .admin()
        .expect("test host administration")
        .thread(&committee(), root.seq)
        .await
        .unwrap();
    assert!(thread.iter().filter_map(TriagePayload::of).any(|t| t.verdict==TriageVerdict::NeedsHuman && t.rule.as_deref()==Some("request")));
}
#[tokio::test]
async fn never_accept_client_delegation_keys_or_upgrade_old_grants() {
    let store = Arc::new(MemoryStore::new());
    let s = start(store.clone()).await;
    let root = parent(&s).await;
    // Replay the shape of a direct grant from before budgets existed.
    let old = NewEvent::new(
        committee(),
        Kind::Note,
        person_addr("alice"),
        "Execution authorized for this request.",
    )
    .in_thread(root.seq)
    .with_id(ExecutionAuthPayload::grant_id(&root))
    .with_to(root.to.clone())
    .with_meta(
        meta::EXECUTION_AUTH,
        ExecutionAuthPayload {
            authorized_by: "alice".parse().unwrap(),
            mode: senate_core::ExecutionAuthMode::Direct,
            note: None,
            target_event_id: Some(root.id.clone()),
        }
        .value(),
    );
    s.running.shutdown().await.unwrap();
    store.append(old).await.unwrap();
    let s = start(store).await;
    let replay = post(&s, &approval(root.seq)).await;
    assert!(replay.duplicate && !replay.event.meta.contains_key("delegation_budget"));
    for key in [
        "delegation",
        "delegation_pending",
        "delegation_budget",
        "delegation_usage",
        "delegation_revoked",
    ] {
        let forged = NewEvent::new(committee(), Kind::Request, agent_addr("lead"), "test SDK")
            .with_meta(key, json!(root.id))
            .to(agent_addr("existing"));
        assert_eq!(
            s.post_event(ALICE, &forged).await.status(),
            StatusCode::FORBIDDEN,
            "{key}"
        );
    }
    assert!(
        !s.post_event(ALICE, &assign(root.seq, "existing", "test SDK"))
            .await
            .status()
            .is_success()
    );
}

#[tokio::test]
async fn approval_covers_only_the_reviewed_task() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let root = parent(&s).await;
    let approved = post(&s, &approval(root.seq)).await.event;
    assert!(ExecutionAuthPayload::grant_of(&approved).is_some());
    assert!(!approved.meta.contains_key("delegation_budget"));
    assert!(
        !s.post_event(ALICE, &assign(root.seq, "existing", "test"))
            .await
            .status()
            .is_success()
    );
}

fn mandate() -> NewEvent {
    NewEvent::new(
        committee(),
        Kind::Request,
        agent_addr("lead"),
        "split refunds into SDK and GUI work",
    )
    .to(agent_addr("lead"))
}

#[tokio::test]
async fn only_the_current_chair_files_one_new_request_to_itself() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let member = NewEvent::new(committee(), Kind::Request, agent_addr("existing"), "x")
        .to(agent_addr("existing"));
    let with_other = mandate().to(agent_addr("existing"));
    let root = post(&s, &mandate()).await.event;
    let follow_up = mandate().in_thread(root.seq);
    for bad in [member, with_other, follow_up] {
        assert_eq!(
            s.post_event(ALICE, &bad).await.status(),
            StatusCode::FORBIDDEN,
            "{bad:?}"
        );
    }
    s.running
        .admin()
        .unwrap()
        .set_chair(&committee(), path("existing"))
        .await
        .unwrap();
    for refused in [mandate(), approval(root.seq)] {
        assert_eq!(
            s.post_event(ALICE, &refused).await.status(),
            StatusCode::FORBIDDEN
        );
    }
}
async fn active(s: &TestServer, e: &Event) -> bool {
    let r = s
        .request(
            Method::GET,
            &format!("/v1/committees/{}/delegation?seq={}", committee(), e.seq),
            ALICE,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    r.json::<Value>().await.unwrap()["event_id"] == json!(e.id)
}

// Replay the two immutable stamps written by a pre-upgrade server.
async fn legacy_child(store: Arc<MemoryStore>) -> (TestServer, Event, Event) {
    let s = start(store.clone()).await;
    let root = parent(&s).await;
    s.running.shutdown().await.unwrap();
    let expiry = chrono::Utc::now() + chrono::TimeDelta::hours(1);
    let grant = ExecutionAuthPayload::grant_id(&root);
    store
        .append(
            NewEvent::new(
                committee(),
                Kind::Note,
                person_addr("alice"),
                "Execution authorized for this request.",
            )
            .in_thread(root.seq)
            .with_id(grant.clone())
            .with_to(root.to.clone())
            .with_meta(
                meta::EXECUTION_AUTH,
                ExecutionAuthPayload {
                    authorized_by: name("alice"),
                    mode: senate_core::ExecutionAuthMode::Direct,
                    note: None,
                    target_event_id: Some(root.id.clone()),
                }
                .value(),
            )
            .with_meta(
                meta::DELEGATION_BUDGET,
                json!({"limit":1,"expires_at":expiry}),
            ),
        )
        .await
        .unwrap();
    let child=store.append(NewEvent::new(committee(),Kind::Request,agent_addr("lead"),"review")
        .to(agent_addr("existing"))
        .with_meta(meta::EXECUTION_AUTH,ExecutionAuthPayload{authorized_by:name("alice"),mode:senate_core::ExecutionAuthMode::Delegated{parent:root.seq,grant_id:grant,command_id:EventId::new(),slot:0,worker:path("existing")},note:None,target_event_id:None}.value())
        .with_meta(meta::DELEGATION,json!({"parent":root.seq,"parent_id":root.id,"scope":"review","slot":0,"expires_at":expiry}))).await.unwrap().event;
    let s = start(store).await;
    assert!(active(&s, &child).await);
    (s, root, child)
}

#[tokio::test]
async fn legacy_child_expiry_and_revocation_survive_restart() {
    let store = Arc::new(MemoryStore::new());
    let (s, root, child) = legacy_child(store.clone()).await;
    let permit = s
        .request(
            Method::GET,
            &senate_core::api::delegation_path(&committee(), child.seq),
            ALICE,
        )
        .send()
        .await
        .unwrap()
        .json::<senate_core::DelegationPermit>()
        .await
        .unwrap();
    let expires = permit.expires_at.unwrap();
    assert!(permit.allows(
        &child,
        &path("existing"),
        &permit.owner,
        expires - chrono::TimeDelta::milliseconds(1)
    ));
    assert!(!permit.allows(&child, &path("existing"), &permit.owner, expires));
    let revoke = command(
        root.seq,
        person_addr("alice"),
        json!({"action":"revoke_delegation"}),
    );
    let first = post(&s, &revoke).await;
    s.running.shutdown().await.unwrap();
    let s = start(store).await;
    assert_eq!(post(&s, &revoke).await.event.id, first.event.id);
    assert!(!active(&s, &child).await);
}

#[tokio::test]
async fn legacy_child_ends_on_archive_takeover_owner_or_seat_change() {
    for change in ["archive", "takeover", "owner", "seat"] {
        let store = Arc::new(MemoryStore::new());
        let (s, root, child) = legacy_child(store.clone()).await;
        match change {
            "seat" => {
                for action in [CommitteeSeatAction::Unseat, CommitteeSeatAction::Join] {
                    let response = s
                        .request(Method::PUT, &committee_seat_path(&committee()), ALICE)
                        .json(&SetCommitteeSeat {
                            senator: path("existing"),
                            action,
                            id: EventId::new(),
                            acted_by: None,
                            duty: None,
                            keep_alias: false,
                        })
                        .send()
                        .await
                        .unwrap();
                    assert!(
                        response.status().is_success(),
                        "{}",
                        response.text().await.unwrap()
                    );
                }
            }
            "owner" => {
                s.running.shutdown().await.unwrap();
                let changed = TestServer::start_configured(store.clone(), |c| {
                    c.roster.speaker = Some("senator::alice".parse().unwrap());
                    c.roster.agents = vec![seated("lead", "alice"), seated("existing", "bob")];
                })
                .await;
                assert!(!active(&changed, &child).await);
                changed.running.shutdown().await.unwrap();
                let s = start(store).await;
                assert!(!active(&s, &child).await);
                continue;
            }
            _ => {
                let mut status = StatusPayload::new(StatusState::Archived);
                if change == "takeover" {
                    status = StatusPayload::new(StatusState::Suspended);
                    status.takeover = Some(name("alice"));
                }
                post(
                    &s,
                    &NewEvent::new(committee(), Kind::Status, person_addr("alice"), "")
                        .in_thread(root.seq)
                        .with_meta(meta::STATUS, status.value()),
                )
                .await;
            }
        }
        s.running.shutdown().await.unwrap();
        let s = start(store).await;
        assert!(!active(&s, &child).await, "{change}");
    }
}
