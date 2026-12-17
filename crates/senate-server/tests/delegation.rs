//! The same two local assignments with an ordinary and a scoped approval.
#![allow(clippy::unwrap_used)]
#[path = "support/common.rs"]
mod common;

use chrono::{Duration, Utc};
use common::*;
use reqwest::{Method, StatusCode};
use senate_core::{
    Address, Event, EventId, ExecutionAuthPayload, Hub, Kind, NewEvent, Seq, TriagePayload,
    TriageVerdict, api::AppendResponse, meta,
};
use senate_log::MemoryStore;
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
fn plan(seq: Seq) -> NewEvent {
    command(
        seq,
        person_addr("alice"),
        json!({"action":"authorize_delegation","plan":{
            "expires_at":Utc::now()+Duration::hours(1),
            "children":[{"scope":"SDK","body":"test SDK","worker":{"seat":"existing"}},{"scope":"GUI","body":"test GUI","worker":"any_owned"}]
        }}),
    )
}
fn assign(seq: Seq, slot: u8, worker: &str, body: &str) -> NewEvent {
    command(
        seq,
        agent_addr("lead"),
        json!({"action":"delegate","worker":worker,"slot":slot,"body":body}),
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
    let thread = s.running.hub.thread(&committee(), root.seq).await.unwrap();
    assert!(thread.iter().filter_map(TriagePayload::of).any(|t| t.verdict==TriageVerdict::NeedsHuman && t.rule.as_deref()==Some("request")));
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

#[tokio::test]
async fn two_workers_need_three_ordinary_approvals_or_one_bounded_approval() {
    for scoped in [false, true] {
        let s = start(Arc::new(MemoryStore::new())).await;
        let root = parent(&s).await;
        let decision = if scoped {
            plan(root.seq)
        } else {
            approval(root.seq)
        };
        post(&s, &decision).await;
        assert!(post(&s, &decision).await.duplicate);
        assert!(s.heartbeat(ALICE, "fresh").await.status().is_success());
        let mut roots = vec![root.seq];
        for (slot, worker, body) in [(0, "existing", "test SDK"), (1, "fresh", "test GUI")] {
            let req = if scoped {
                assign(root.seq, slot, worker, body)
            } else {
                NewEvent::new(committee(), Kind::Request, agent_addr("lead"), body)
                    .to(agent_addr(worker))
            };
            let child = post(&s, &req).await.event;
            roots.push(child.seq);
            if scoped {
                assert_eq!(child.meta["delegation"]["parent"], json!(root.seq));
                assert_eq!(child.meta["delegation"]["parent_id"], json!(root.id));
                assert_eq!(
                    child.meta[meta::EXECUTION_AUTH]["mode"]["kind"],
                    "delegated"
                );
                assert!(active(&s, &child).await);
                assert!(post(&s, &req).await.duplicate);
            } else {
                parked(&s, &child).await;
                post(&s, &approval(child.seq)).await;
            }
        }
        let mut approvals = 0;
        for seq in roots {
            approvals += s
                .running
                .hub
                .thread(&committee(), seq)
                .await
                .unwrap()
                .iter()
                .filter_map(ExecutionAuthPayload::grant_of)
                .count();
        }
        assert_eq!(approvals, if scoped { 1 } else { 3 });
    }
}

#[tokio::test]
async fn never_accept_client_delegation_keys_or_upgrade_old_grants() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let root = parent(&s).await;
    post(&s, &approval(root.seq)).await;
    for key in [
        "delegation",
        "delegation_pending",
        "delegation_plan",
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
        !s.post_event(ALICE, &plan(root.seq))
            .await
            .status()
            .is_success()
    );
    assert!(
        !s.post_event(ALICE, &assign(root.seq, 0, "existing", "test SDK"))
            .await
            .status()
            .is_success()
    );
}

#[tokio::test]
async fn unverified_scope_parks_and_no_delegation_to_grandchildren() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let root = parent(&s).await;
    post(&s, &plan(root.seq)).await;
    for req in [
        assign(root.seq, 0, "existing", "publish"),
        assign(root.seq, 7, "existing", "test SDK"),
    ] {
        let child = post(&s, &req).await.event;
        parked(&s, &child).await;
        assert_eq!(child.meta["delegation"]["parent"], json!(root.seq));
        post(&s, &approval(child.seq)).await;
    }
    let child = post(&s, &assign(root.seq, 0, "existing", "test SDK"))
        .await
        .event;
    let mut grandchild = assign(child.seq, 0, "lead", "test SDK");
    grandchild.from = agent_addr("existing");
    let mut impostor = assign(root.seq, 0, "existing", "test SDK");
    impostor.from = agent_addr("fresh");
    for bad in [grandchild, impostor, plan(child.seq), approval(child.seq)] {
        assert!(!s.post_event(ALICE, &bad).await.status().is_success());
    }
}

#[tokio::test]
async fn one_slot_one_root_even_concurrently_and_revoke_survives_restart() {
    let store = Arc::new(MemoryStore::new());
    let s = start(store.clone()).await;
    let root = parent(&s).await;
    let decision = plan(root.seq);
    let grant = post(&s, &decision).await.event;
    let req = assign(root.seq, 0, "existing", "test SDK");
    let other = req.clone().with_id(EventId::new());
    let (a, b) = tokio::join!(post(&s, &req), post(&s, &other));
    assert_ne!(a.duplicate, b.duplicate);
    assert_eq!(a.event, b.event);
    s.running.shutdown().await.unwrap();
    let s = start(store.clone()).await;
    assert!(active(&s, &a.event).await);
    let revoke = command(
        root.seq,
        person_addr("alice"),
        json!({"action":"revoke_delegation"}),
    );
    assert_eq!(
        post(&s, &revoke).await.event.meta["delegation_revoked"],
        json!(grant.id)
    );
    assert!(post(&s, &revoke).await.duplicate);
    s.running.shutdown().await.unwrap();
    let s = start(store).await;
    assert!(!active(&s, &a.event).await);
    // The child had passed operation checks before revocation. Reproduce
    // its arrival at the serialized writer after the revocation, bypassing
    // the operation's fresh checks. Even a duplicate must be refused.
    let pending: NewEvent = serde_json::from_value(json!(a.event)).unwrap();
    assert!(s.running.hub.append(pending).await.is_err());
    for retry in [req, decision, assign(root.seq, 1, "existing", "test GUI")] {
        assert!(!s.post_event(ALICE, &retry).await.status().is_success());
    }
}

#[tokio::test]
async fn scope_mismatch_requires_a_person_even_with_an_independent_seat_grant() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let root = parent(&s).await;
    post(&s, &plan(root.seq)).await;
    let grant=NewEvent::new(committee(),Kind::Note,person_addr("alice"),"grant").with_meta(meta::SEAT_GRANT,json!({
        "committee":committee(),"target_seat":"existing","granted_by":"alice","grantee":"alice","include_their_agents":true
    }));
    post(&s, &grant).await;
    let ordinary = NewEvent::new(committee(), Kind::Request, agent_addr("lead"), "ordinary")
        .to(agent_addr("existing"));
    let accepted = post(&s, &ordinary).await.event;
    assert!(
        s.running
            .hub
            .thread(&committee(), accepted.seq)
            .await
            .unwrap()
            .iter()
            .filter_map(TriagePayload::of)
            .any(|t| t.verdict == TriageVerdict::Agent)
    );
    let mismatch = post(&s, &assign(root.seq, 0, "existing", "different work"))
        .await
        .event;
    parked(&s, &mismatch).await;
}

#[tokio::test]
async fn forwarded_parent_cannot_expand_to_other_owners_committees_or_roles() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let origin = senate_core::Origin {
        locator: "/senate::commons::senator::bob".parse().unwrap(),
        thread: Seq(1),
    };
    let request = NewEvent::new(
        committee(),
        Kind::Request,
        Address::Speaker,
        "split and test",
    )
    .to(agent_addr("lead"))
    .with_meta(meta::ACTED_BY, json!("alice"))
    .with_meta(meta::ORIGIN, origin.value());
    let root = post(&s, &request).await.event;
    let mut foreign = plan(root.seq);
    foreign.from = person_addr("bob");
    assert!(!s.post_event(BOB, &foreign).await.status().is_success());
    let grant = post(&s, &plan(root.seq)).await.event;
    assert!(active(&s, &grant).await);
    assert!(s.heartbeat(BOB, "elsewhere").await.status().is_success());
    for seat in ["lead", "elsewhere", "fresh", "alice"] {
        assert!(
            !s.post_event(ALICE, &assign(root.seq, 1, seat, "test GUI"))
                .await
                .status()
                .is_success(),
            "{seat}"
        );
    }
    let req = assign(root.seq, 0, "existing", "test SDK");
    let cross = s
        .request(
            Method::POST,
            &senate_core::api::events_path(&committee()),
            ALICE,
        )
        .header(senate_core::api::CALLER_COMMITTEE_HEADER, "commons")
        .json(&req)
        .send()
        .await
        .unwrap();
    assert!(!cross.status().is_success());
    let child = post(&s, &req).await.event;
    let read = s
        .request(
            Method::GET,
            &format!(
                "/v1/committees/{}/delegation?seq={}",
                committee(),
                child.seq
            ),
            BOB,
        )
        .send()
        .await
        .unwrap();
    assert!(read.json::<Value>().await.unwrap().is_null());
    let forged = request.with_id(EventId::new()).with_meta(
        meta::EXECUTION_AUTH,
        child.meta[meta::EXECUTION_AUTH].clone(),
    );
    assert_eq!(
        s.post_event(ALICE, &forged).await.status(),
        StatusCode::FORBIDDEN
    );
    s.running
        .hub
        .set_chair(&committee(), path("existing"))
        .await
        .unwrap();
    assert!(!active(&s, &grant).await);
    assert!(!active(&s, &child).await);
    assert!(!s.post_event(ALICE, &req).await.status().is_success());
}

#[tokio::test]
async fn reject_empty_oversized_and_expired_plans_before_the_decision() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let root = parent(&s).await;
    let op = "thread_operation";
    let mut decision = plan(root.seq);
    let child = decision.meta[op]["plan"]["children"][0].clone();
    for count in [0, 9] {
        decision.meta[op]["plan"]["children"] = json!(vec![child.clone(); count]);
        assert_eq!(
            s.post_event(ALICE, &decision).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    decision.meta[op]["plan"]["children"] = json!([child]);
    for at in [
        Utc::now() - Duration::hours(1),
        Utc::now() + Duration::hours(25),
    ] {
        decision.meta[op]["plan"]["expires_at"] = json!(at);
        assert_eq!(
            s.post_event(ALICE, &decision).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    decision.meta[op]["plan"]["expires_at"] = json!(Utc::now() + Duration::hours(1));
    post(&s, &decision).await;
}
