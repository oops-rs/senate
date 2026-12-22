#![allow(clippy::unwrap_used)]
#[path = "support/common.rs"]
mod common;

use common::*;
use reqwest::StatusCode;
use senate_core::{
    Address, Event, ExecutionAuthPayload, Kind, NewEvent, Seq, TriagePayload, TriageVerdict,
    api::AppendResponse, meta,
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
