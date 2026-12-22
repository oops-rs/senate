//! A direct approval of a chair request can cover bounded local assignments.
#![allow(clippy::unwrap_used)]
#[path = "support/common.rs"]
mod common;

use chrono::{Duration, Utc};
use common::*;
use reqwest::{Method, StatusCode};
use senate_core::{
    Address, Event, EventId, ExecutionAuthPayload, Kind, NewEvent, Seq, TriagePayload,
    TriageVerdict, api::AppendResponse, meta,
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
        let decision = approval(root.seq);
        post(&s, &decision).await;
        assert!(post(&s, &decision).await.duplicate);
        assert!(s.heartbeat(ALICE, "fresh").await.status().is_success());
        let mut roots = vec![root.seq];
        for (slot, worker, body) in [(0, "existing", "test SDK"), (1, "fresh", "test GUI")] {
            let req = if scoped {
                assign(root.seq, worker, body)
            } else {
                NewEvent::new(committee(), Kind::Request, agent_addr("lead"), body)
                    .to(agent_addr(worker))
            };
            let child = post(&s, &req).await.event;
            roots.push(child.seq);
            if scoped {
                assert_eq!(child.meta["delegation"]["parent"], json!(root.seq));
                assert_eq!(child.meta["delegation"]["parent_id"], json!(root.id));
                assert_eq!(child.meta["delegation"]["slot"], slot);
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
                .admin()
                .expect("test host administration")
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
async fn a_budgetless_decision_winning_the_writer_race_stays_budgetless() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let root = parent(&s).await;
    let first = s
        .request(
            Method::POST,
            &senate_core::api::events_path(&committee()),
            ALICE,
        )
        .header(senate_core::api::CALLER_COMMITTEE_HEADER, "commons")
        .json(&approval(root.seq))
        .send()
        .await
        .unwrap()
        .json::<AppendResponse>()
        .await
        .unwrap()
        .event;
    assert!(!first.meta.contains_key(meta::DELEGATION_BUDGET));

    // Deliver the local decision computed before the cross-committee
    // approval reached the serialized writer. Only the first terms count.
    let late = NewEvent::new(committee(), Kind::Note, first.from.clone(), &first.body)
        .in_thread(root.seq)
        .with_to(first.to.clone())
        .with_meta(
            meta::EXECUTION_AUTH,
            first.meta[meta::EXECUTION_AUTH].clone(),
        )
        .with_meta(
            meta::DELEGATION_BUDGET,
            json!({
                "limit": 8, "expires_at": Utc::now() + Duration::hours(24)
            }),
        );
    let replay = s
        .running
        .admin()
        .expect("test host administration")
        .append(late)
        .await
        .unwrap();
    assert!(replay.duplicate);
    assert_eq!(replay.event, first);
}

#[tokio::test]
async fn no_delegation_to_grandchildren_or_by_other_seats() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let root = parent(&s).await;
    post(&s, &approval(root.seq)).await;
    let child = post(&s, &assign(root.seq, "existing", "test SDK"))
        .await
        .event;
    let mut grandchild = assign(child.seq, "lead", "test SDK");
    grandchild.from = agent_addr("existing");
    let mut impostor = assign(root.seq, "existing", "test SDK");
    impostor.from = agent_addr("fresh");
    for bad in [grandchild, impostor, approval(child.seq)] {
        assert!(!s.post_event(ALICE, &bad).await.status().is_success());
    }
}

#[tokio::test]
async fn one_slot_one_root_even_concurrently_and_revoke_survives_restart() {
    let store = Arc::new(MemoryStore::new());
    let s = start(store.clone()).await;
    let root = parent(&s).await;
    let decision = approval(root.seq);
    let grant = post(&s, &decision).await.event;
    let req = assign(root.seq, "existing", "test SDK");
    let other = req.clone();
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
    assert!(
        s.running
            .admin()
            .expect("test host administration")
            .append(pending)
            .await
            .is_err()
    );
    for retry in [req, assign(root.seq, "existing", "test GUI")] {
        assert!(!s.post_event(ALICE, &retry).await.status().is_success());
    }
}

#[tokio::test]
async fn ninth_requires_a_person_even_with_an_independent_seat_grant() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let root = parent(&s).await;
    post(&s, &approval(root.seq)).await;
    let grant=NewEvent::new(committee(),Kind::Note,person_addr("alice"),"grant").with_meta(meta::SEAT_GRANT,json!({
        "committee":committee(),"target_seat":"existing","granted_by":"alice","grantee":"alice","include_their_agents":true
    }));
    post(&s, &grant).await;
    let ordinary = NewEvent::new(committee(), Kind::Request, agent_addr("lead"), "ordinary")
        .to(agent_addr("existing"));
    let accepted = post(&s, &ordinary).await.event;
    assert!(
        s.running
            .admin()
            .expect("test host administration")
            .thread(&committee(), accepted.seq)
            .await
            .unwrap()
            .iter()
            .filter_map(TriagePayload::of)
            .any(|t| t.verdict == TriageVerdict::Agent)
    );
    let first = assign(root.seq, "existing", "initial idea");
    let start = post(&s, &first).await.event;
    for slot in 1..8 {
        let child = post(
            &s,
            &assign(root.seq, "existing", &format!("dynamic {slot}")),
        )
        .await
        .event;
        assert_eq!(child.meta["delegation"]["slot"], slot);
        assert!(active(&s, &child).await);
    }
    assert_eq!(post(&s, &first).await.event, start);
    let ninth = assign(root.seq, "existing", "different work");
    let mismatch = post(&s, &ninth).await.event;
    parked(&s, &mismatch).await;
    assert!(post(&s, &ninth).await.duplicate);
    let history = s
        .running
        .admin()
        .expect("test host administration")
        .thread(&committee(), root.seq)
        .await
        .unwrap();
    let usage: Vec<_> = history
        .iter()
        .filter_map(|e| e.meta.get("delegation_usage"))
        .collect();
    assert_eq!(usage.len(), 9);
    for (i, u) in usage.iter().take(8).enumerate() {
        assert_eq!(u["used"], i + 1);
        assert_eq!(u["remaining"], 7 - i);
        assert_eq!(u["slot"], i);
    }
    assert_eq!(usage[0]["child"], json!(start.seq));
    assert_eq!(usage[8]["child"], json!(mismatch.seq));
    assert_eq!(usage[8]["remaining"], 0);
    assert!(usage[8].get("slot").is_none());
    let direct = post(&s, &approval(mismatch.seq)).await.event;
    assert!(!direct.meta.contains_key("delegation_budget"));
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
    let mut foreign = approval(root.seq);
    foreign.from = person_addr("bob");
    // A different person's ordinary approval still has its old meaning.
    // It cannot grant a budget for Alice's chair.
    let foreign = s
        .post_event(BOB, &foreign)
        .await
        .json::<AppendResponse>()
        .await
        .unwrap()
        .event;
    assert!(!foreign.meta.contains_key("delegation_budget"));
    assert!(
        !s.post_event(ALICE, &assign(root.seq, "existing", "test"))
            .await
            .status()
            .is_success()
    );
    let root = post(&s, &request.clone().with_id(EventId::new()))
        .await
        .event;
    let grant = post(&s, &approval(root.seq)).await.event;
    assert!(active(&s, &grant).await);
    let replay = s
        .request(
            Method::POST,
            &senate_core::api::events_path(&committee()),
            ALICE,
        )
        .header(senate_core::api::CALLER_COMMITTEE_HEADER, "commons")
        .json(&approval(root.seq))
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::OK);
    let replay = replay.json::<AppendResponse>().await.unwrap();
    assert!(replay.duplicate);
    assert_eq!(replay.event, grant);
    assert!(s.heartbeat(BOB, "elsewhere").await.status().is_success());
    for seat in ["lead", "elsewhere", "alice"] {
        assert!(
            !s.post_event(ALICE, &assign(root.seq, seat, "test GUI"))
                .await
                .status()
                .is_success(),
            "{seat}"
        );
    }
    let req = assign(root.seq, "existing", "test SDK");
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
        .admin()
        .expect("test host administration")
        .set_chair(&committee(), path("existing"))
        .await
        .unwrap();
    assert!(!active(&s, &grant).await);
    assert!(!active(&s, &child).await);
    assert!(!s.post_event(ALICE, &req).await.status().is_success());
    s.running
        .admin()
        .expect("test host administration")
        .set_chair(&committee(), path("lead"))
        .await
        .unwrap();
    assert!(
        !active(&s, &child).await,
        "reappointment cannot revive the old grant"
    );
    assert!(!s.post_event(ALICE, &req).await.status().is_success());
}

#[tokio::test]
async fn direct_chair_only_and_server_limits_are_durable() {
    let store = Arc::new(MemoryStore::new());
    let s = TestServer::start_configured(store.clone(), |c| {
        c.roster.speaker = Some("senator::alice".parse().unwrap());
        c.roster.agents = ["lead", "existing"].map(|a| seated(a, "alice")).into();
        c.delegation.max_children = 1;
        c.delegation.ttl_seconds = 300;
    })
    .await;
    for seat in ["lead", "existing"] {
        assert!(s.heartbeat(ALICE, seat).await.status().is_success());
    }
    let ordinary = NewEvent::new(committee(), Kind::Request, agent_addr("lead"), "one thing")
        .to(agent_addr("existing"));
    let task = post(&s, &ordinary).await.event;
    let decision = post(&s, &approval(task.seq)).await.event;
    assert!(!decision.meta.contains_key("delegation_budget"));
    let root = parent(&s).await;
    let now = Utc::now();
    let decision = post(&s, &approval(root.seq)).await.event;
    let budget = &decision.meta["delegation_budget"];
    assert_eq!(budget["limit"], 1);
    let deadline: chrono::DateTime<Utc> =
        serde_json::from_value(budget["expires_at"].clone()).unwrap();
    assert!(
        deadline >= now + Duration::seconds(299) && deadline <= Utc::now() + Duration::seconds(300)
    );
    s.running.shutdown().await.unwrap();
    let s = start(store).await;
    assert_eq!(post(&s, &approval(root.seq)).await.event, decision);
    let a = assign(root.seq, "existing", "work A");
    let b = assign(root.seq, "existing", "work B");
    let (a, b) = tokio::join!(post(&s, &a), post(&s, &b));
    assert_ne!(active(&s, &a.event).await, active(&s, &b.event).await);
    let held = if active(&s, &a.event).await { b } else { a };
    parked(&s, &held.event).await;
}

#[tokio::test]
async fn archive_and_takeover_stop_pending_children_and_all_retries() {
    use senate_core::{StatusPayload, StatusState};
    for takeover in [false, true] {
        let s = start(Arc::new(MemoryStore::new())).await;
        let root = parent(&s).await;
        let approval = approval(root.seq);
        let grant = post(&s, &approval).await.event;
        let request = assign(root.seq, "existing", "pending");
        let child = post(&s, &request).await.event;
        assert!(active(&s, &child).await);
        let mut status = StatusPayload::new(StatusState::Archived);
        if takeover {
            status = StatusPayload::new(StatusState::Suspended);
            status.takeover = Some("alice".parse().unwrap());
        }
        let change = NewEvent::new(committee(), Kind::Status, person_addr("alice"), "")
            .in_thread(root.seq)
            .with_meta(meta::STATUS, status.value());
        post(&s, &change).await;
        assert!(!active(&s, &grant).await);
        assert!(!active(&s, &child).await);
        for retry in [request, assign(root.seq, "existing", "new")] {
            assert!(!s.post_event(ALICE, &retry).await.status().is_success());
        }
    }
}

#[tokio::test]
async fn unrelated_notes_cannot_block_approval_child_or_revocation() {
    for collision in ["grant", "child", "revoke"] {
        let s = start(Arc::new(MemoryStore::new())).await;
        let root = parent(&s).await;
        let unrelated = NewEvent::new(
            committee(),
            Kind::Note,
            agent_addr("requester"),
            "unrelated",
        );
        if collision == "grant" {
            let note = unrelated
                .clone()
                .with_id(ExecutionAuthPayload::grant_id(&root));
            assert!(s.post_event(BOB, &note).await.status().is_success());
        }
        let grant = post(&s, &approval(root.seq)).await.event;
        if collision == "child" {
            let note = unrelated.clone().with_id(EventId::derived(
                grant.id.timestamp_ms(),
                &format!("delegation:{}:0", grant.id),
            ));
            assert!(s.post_event(BOB, &note).await.status().is_success());
        }
        let req = assign(root.seq, "existing", "review");
        let child = post(&s, &req).await.event;
        assert!(active(&s, &child).await);
        let changed = assign(root.seq, "existing", "different").with_id(req.id.clone());
        assert_eq!(
            s.post_event(ALICE, &changed).await.status(),
            StatusCode::CONFLICT
        );
        if collision == "revoke" {
            let note = unrelated.with_id(EventId::derived(
                root.ts.timestamp_millis().cast_unsigned(),
                &format!("revoke-delegation:{}:{}", root.id, grant.id),
            ));
            assert!(s.post_event(BOB, &note).await.status().is_success());
        }
        let revoke = command(
            root.seq,
            person_addr("alice"),
            json!({"action":"revoke_delegation"}),
        );
        post(&s, &revoke).await;
        assert!(!active(&s, &child).await);
        assert!(post(&s, &revoke).await.duplicate);
        assert!(post(&s, &approval(root.seq)).await.duplicate);
        assert!(senate_core::delegation::grant_id(&grant).is_none());
    }
}

#[tokio::test]
async fn unrelated_participant_status_does_not_revoke_the_grant() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let root = parent(&s).await;
    post(&s, &approval(root.seq)).await;
    let req = assign(root.seq, "existing", "review");
    let child = post(&s, &req).await.event;
    let status = senate_core::StatusPayload::new(senate_core::StatusState::Archived);
    let note = NewEvent::new(committee(), Kind::Status, agent_addr("requester"), "")
        .in_thread(root.seq)
        .with_meta(meta::STATUS, status.value());
    assert!(s.post_event(BOB, &note).await.status().is_success());
    assert!(active(&s, &child).await);
    assert!(post(&s, &req).await.duplicate);
}

#[tokio::test]
async fn privileged_workers_require_a_person_even_when_promoted_after_assignment() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let root = parent(&s).await;
    post(&s, &approval(root.seq)).await;
    let first = assign(root.seq, "existing", "review");
    let child = post(&s, &first).await.event;
    assert!(active(&s, &child).await);
    let route = senate_core::api::secretaries_of_path(&path("alice"));
    let response = s
        .request(Method::PUT, &route, ALICE)
        .json(&json!({
            "secretaries": ["existing"],
            "execution_proxies": [{"secretary": "existing", "expires_at": null}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let next = assign(root.seq, "existing", "another review");
    let pending = post(&s, &next).await.event;
    parked(&s, &pending).await;
    assert!(post(&s, &next).await.duplicate);
    assert!(!active(&s, &child).await);
    assert_eq!(
        s.post_event(ALICE, &first).await.status(),
        StatusCode::FORBIDDEN
    );
    // Removing the privilege cannot upgrade a held request on replay.
    let response = s
        .request(Method::PUT, &route, ALICE)
        .json(&json!({"secretaries": [], "execution_proxies": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let replay = post(&s, &next).await;
    assert!(replay.duplicate);
    assert_eq!(replay.event, pending);
    assert!(s.heartbeat(ALICE, "fresh").await.status().is_success());
    let normal = post(&s, &assign(root.seq, "fresh", "test")).await.event;
    assert_eq!(normal.meta["delegation"]["slot"], 1);
}

#[tokio::test]
async fn secretary_outside_the_speaker_desk_still_needs_a_person() {
    let s = TestServer::start_configured(Arc::new(MemoryStore::new()), |c| {
        c.roster.speaker = Some("senator::alice".parse().unwrap());
        c.roster.agents = ["lead", "sec"].map(|a| seated(a, "alice")).into();
        c.roster.secretaries = [(path("lead"), vec![path("sec")])].into_iter().collect();
    })
    .await;
    for a in ["lead", "sec"] {
        assert!(s.heartbeat(ALICE, a).await.status().is_success());
    }
    let root = parent(&s).await;
    post(&s, &approval(root.seq)).await;
    let pending = post(&s, &assign(root.seq, "sec", "test")).await.event;
    parked(&s, &pending).await;
}

#[tokio::test]
async fn an_agent_working_the_desk_without_a_proxy_needs_a_person() {
    let s = TestServer::start_configured(Arc::new(MemoryStore::new()), |c| {
        c.roster.speaker = Some("senator::desk".parse().unwrap());
        c.roster.agents = ["lead", "desk"].map(|a| seated(a, "alice")).into();
    })
    .await;
    for a in ["lead", "desk"] {
        assert!(s.heartbeat(ALICE, a).await.status().is_success());
    }
    let root = parent(&s).await;
    post(&s, &approval(root.seq)).await;
    let pending = post(&s, &assign(root.seq, "desk", "test")).await.event;
    parked(&s, &pending).await;
}

#[tokio::test]
async fn an_unjoined_local_worker_needs_a_person() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let root = parent(&s).await;
    post(&s, &approval(root.seq)).await;
    let req = assign(root.seq, "fresh", "before join");
    let child = post(&s, &req).await.event;
    parked(&s, &child).await;
    assert!(s.heartbeat(ALICE, "fresh").await.status().is_success());
    assert_eq!(post(&s, &req).await.event, child);
    let next = post(&s, &assign(root.seq, "fresh", "after join"))
        .await
        .event;
    assert_eq!(next.meta["delegation"]["slot"], 0);
}

#[tokio::test]
async fn confirmation_binds_the_displayed_budget_deadline_and_root() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let root = parent(&s).await;
    let read = s
        .request(
            Method::GET,
            &format!(
                "/v1/committees/{}/delegation/preview?seq={}",
                committee(),
                root.seq
            ),
            ALICE,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), StatusCode::OK);
    let preview = read.json::<Value>().await.unwrap();
    assert_eq!(preview["root_id"], json!(root.id));
    assert_eq!(preview["budget"]["limit"], 8);
    let approve = |p: &Value| {
        command(
            root.seq,
            person_addr("alice"),
            json!({"action":"confirm_authorization","preview":p}),
        )
    };
    for (key, value) in [
        ("limit", json!(9)),
        ("expires_at", json!(Utc::now() + Duration::hours(48))),
        ("expires_at", json!(Utc::now() - Duration::hours(1))),
    ] {
        let mut bad = preview.clone();
        bad["budget"][key] = value;
        assert!(
            !s.post_event(ALICE, &approve(&bad))
                .await
                .status()
                .is_success()
        );
    }
    let mut bad = preview.clone();
    bad["root_id"] = json!(EventId::new());
    assert!(
        !s.post_event(ALICE, &approve(&bad))
            .await
            .status()
            .is_success()
    );
    let grant = post(&s, &approve(&preview)).await.event;
    assert_eq!(grant.meta["delegation_budget"], preview["budget"]);
    assert!(post(&s, &approval(root.seq)).await.duplicate);
}

#[tokio::test]
async fn unseating_and_rejoining_cannot_revive_a_budget() {
    use senate_core::{
        CommitteeSeatAction,
        api::{SetCommitteeSeat, committee_seat_path},
    };
    let store = Arc::new(MemoryStore::new());
    let s = start(store.clone()).await;
    let root = parent(&s).await;
    post(&s, &approval(root.seq)).await;
    let req = assign(root.seq, "existing", "review");
    let child = post(&s, &req).await.event;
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
    s.running.shutdown().await.unwrap();
    let s = start(store).await;
    assert!(!active(&s, &child).await);
    assert!(!s.post_event(ALICE, &req).await.status().is_success());
}

#[tokio::test]
async fn owner_change_survives_return_to_original_owner() {
    let store = Arc::new(MemoryStore::new());
    let s = start(store.clone()).await;
    let root = parent(&s).await;
    let grant = post(&s, &approval(root.seq)).await.event;
    let req = assign(root.seq, "existing", "review");
    let child = post(&s, &req).await.event;
    assert!(active(&s, &child).await);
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
    assert!(!s.post_event(ALICE, &req).await.status().is_success());
    let history = s
        .running
        .admin()
        .expect("test host administration")
        .thread(&committee(), root.seq)
        .await
        .unwrap();
    let revoked = history
        .iter()
        .find(|e| e.meta.get(meta::DELEGATION_REVOKED) == Some(&json!(grant.id)))
        .unwrap();
    let revoke = command(
        root.seq,
        person_addr("alice"),
        json!({"action":"revoke_delegation"}),
    );
    for _ in 0..2 {
        let replay = post(&s, &revoke).await;
        assert!(replay.duplicate);
        assert_eq!(&replay.event, revoked);
    }
    assert_eq!(
        s.running
            .admin()
            .expect("test host administration")
            .thread(&committee(), root.seq)
            .await
            .unwrap(),
        history
    );
}

#[tokio::test]
async fn assignment_expiry_is_exclusive_at_handoff() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let root = parent(&s).await;
    post(&s, &approval(root.seq)).await;
    let child = post(&s, &assign(root.seq, "existing", "pending"))
        .await
        .event;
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
    assert!(permit.allows(
        &child,
        &path("existing"),
        &permit.owner,
        permit.expires_at.unwrap() - Duration::milliseconds(1)
    ));
    assert!(!permit.allows(
        &child,
        &path("existing"),
        &permit.owner,
        permit.expires_at.unwrap()
    ));
}

#[tokio::test]
async fn an_unjoined_chair_still_takes_a_direct_approval_and_delegates_once_joined() {
    let s = TestServer::start_configured(Arc::new(MemoryStore::new()), |c| {
        c.roster.speaker = Some("senator::alice".parse().unwrap());
        c.roster.agents = ["lead", "existing"].map(|a| seated(a, "alice")).into();
    })
    .await;
    // The chair takes its seat by writing, as an embedded host's agent does,
    // without ever joining through a heartbeat.
    let note = NewEvent::new(committee(), Kind::Note, agent_addr("lead"), "ready");
    assert!(s.post_event(ALICE, &note).await.status().is_success());
    assert!(s.heartbeat(ALICE, "existing").await.status().is_success());
    let root = parent(&s).await;
    let decision = post(&s, &approval(root.seq)).await.event;
    assert!(ExecutionAuthPayload::of(&decision).is_some());
    let req = assign(root.seq, "existing", "review");
    assert!(!s.post_event(ALICE, &req).await.status().is_success());
    assert!(s.heartbeat(ALICE, "lead").await.status().is_success());
    let child = post(&s, &req).await.event;
    assert!(active(&s, &child).await);
}

/// The chair's own request for a mandate, filed when its task came only
/// from its terminal.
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
async fn a_chairs_own_mandate_parks_until_its_person_approves_then_delegates() {
    let s = start(Arc::new(MemoryStore::new())).await;
    // A seat grant that covers Alice's agents asking the chair does not
    // release the chair's request to itself.
    let grant = NewEvent::new(committee(), Kind::Note, person_addr("alice"), "grant").with_meta(
        meta::SEAT_GRANT,
        json!({
            "committee":committee(),"target_seat":"lead","granted_by":"alice","grantee":"alice","include_their_agents":true
        }),
    );
    post(&s, &grant).await;
    let root = post(&s, &mandate()).await.event;
    parked(&s, &root).await;
    let thread = s
        .running
        .admin()
        .expect("test host administration")
        .thread(&committee(), root.seq)
        .await
        .unwrap();
    assert!(
        !thread
            .iter()
            .filter_map(TriagePayload::of)
            .any(|t| t.verdict == TriageVerdict::Agent),
        "{thread:?}"
    );

    let decision = post(&s, &approval(root.seq)).await.event;
    assert_eq!(decision.to, vec![agent_addr("lead")]);
    assert!(decision.meta.contains_key(meta::DELEGATION_BUDGET));
    assert!(s.heartbeat(ALICE, "fresh").await.status().is_success());
    for (slot, worker) in [(0, "existing"), (1, "fresh")] {
        let child = post(&s, &assign(root.seq, worker, "test")).await.event;
        assert_eq!(child.meta["delegation"]["slot"], slot);
        assert_eq!(
            child.meta[meta::EXECUTION_AUTH]["mode"]["kind"],
            "delegated"
        );
        assert!(active(&s, &child).await);
        let child_thread = s
            .running
            .admin()
            .expect("test host administration")
            .thread(&committee(), child.seq)
            .await
            .unwrap();
        assert!(
            !child_thread
                .iter()
                .filter_map(TriagePayload::of)
                .any(|t| t.verdict == TriageVerdict::NeedsHuman),
            "no second approval: {child_thread:?}"
        );
    }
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
}

#[tokio::test]
async fn a_replaced_chairs_mandate_lapses() {
    let s = start(Arc::new(MemoryStore::new())).await;
    // Replaced before approval: the person cannot approve it.
    let early = post(&s, &mandate()).await.event;
    let approved = post(&s, &mandate()).await.event;
    post(&s, &approval(approved.seq)).await;
    let child = post(&s, &assign(approved.seq, "existing", "test"))
        .await
        .event;
    assert!(active(&s, &child).await);
    s.running
        .admin()
        .expect("test host administration")
        .set_chair(&committee(), path("existing"))
        .await
        .unwrap();
    assert_eq!(
        s.post_event(ALICE, &approval(early.seq)).await.status(),
        StatusCode::FORBIDDEN
    );
    // Replaced after approval: nothing more under it, nothing pending.
    assert!(!active(&s, &child).await);
    assert!(
        !s.post_event(ALICE, &assign(approved.seq, "fresh", "more"))
            .await
            .status()
            .is_success()
    );
    // The old chair can no longer file one either.
    assert_eq!(
        s.post_event(ALICE, &mandate()).await.status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn a_refused_or_revoked_mandate_delivers_nothing() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let refused = post(&s, &mandate()).await.event;
    post(
        &s,
        &command(
            refused.seq,
            person_addr("alice"),
            json!({"action":"authorize","refuse":true}),
        ),
    )
    .await;
    assert!(
        !s.post_event(ALICE, &assign(refused.seq, "existing", "test"))
            .await
            .status()
            .is_success()
    );

    let root = post(&s, &mandate()).await.event;
    post(&s, &approval(root.seq)).await;
    let child = post(&s, &assign(root.seq, "existing", "test")).await.event;
    assert!(active(&s, &child).await);
    post(
        &s,
        &command(
            root.seq,
            person_addr("alice"),
            json!({"action":"revoke_delegation"}),
        ),
    )
    .await;
    assert!(!active(&s, &child).await);
    assert!(
        !s.post_event(ALICE, &assign(root.seq, "existing", "again"))
            .await
            .status()
            .is_success()
    );
}

#[tokio::test]
async fn no_proxy_or_other_committee_decides_a_chairs_mandate() {
    let s = start(Arc::new(MemoryStore::new())).await;
    let route = senate_core::api::secretaries_of_path(&path("alice"));
    let response = s
        .request(Method::PUT, &route, ALICE)
        .json(&json!({
            "secretaries": ["existing"],
            "execution_proxies": [{"secretary": "existing", "expires_at": null}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let by_proxy = |seq| {
        command(
            seq,
            agent_addr("existing"),
            json!({"action":"authorize","refuse":false}),
        )
    };
    // The same proxy can approve an ordinary request to the chair.
    let ordinary = parent(&s).await;
    post(&s, &by_proxy(ordinary.seq)).await;

    let root = post(&s, &mandate()).await.event;
    assert_eq!(
        s.post_event(ALICE, &by_proxy(root.seq)).await.status(),
        StatusCode::FORBIDDEN
    );
    let elsewhere = s
        .request(
            Method::POST,
            &senate_core::api::events_path(&committee()),
            ALICE,
        )
        .header(senate_core::api::CALLER_COMMITTEE_HEADER, "commons")
        .json(&approval(root.seq))
        .send()
        .await
        .unwrap();
    assert_eq!(elsewhere.status(), StatusCode::FORBIDDEN);
    let thread = s
        .running
        .admin()
        .expect("test host administration")
        .thread(&committee(), root.seq)
        .await
        .unwrap();
    assert!(
        !thread
            .iter()
            .any(|e| ExecutionAuthPayload::grant_of(e).is_some()),
        "{thread:?}"
    );
    // Its person still can.
    assert!(
        post(&s, &approval(root.seq))
            .await
            .event
            .meta
            .contains_key(meta::DELEGATION_BUDGET)
    );
}
