//! Person-scoped batch authorization at the server: only a person grants or
//! revokes a plan, as themselves; a dispatch is a root request with its
//! derived id, stored once however often it is retried.

#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use chrono::{Duration, Utc};
use common::*;
use reqwest::StatusCode;
use senate_core::api::AppendResponse;
use senate_core::{
    Address, BatchAction, BatchContext, BatchDispatch, BatchPlan, BatchPlanRevocation,
    BatchReceipt, BatchReceiptPhase, EventId, Kind, NewEvent, Seq, TriagePayload, TriageVerdict,
    meta,
};

const SHA: &str = "0a6e8a10c0ffee0a6e8a10c0ffee0a6e8a10c0ff";

async fn ok(server: &TestServer, token: &str, event: &NewEvent) -> AppendResponse {
    let response = server.post_event(token, event).await;
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{text}");
    serde_json::from_str(&text).unwrap()
}

async fn refused(server: &TestServer, token: &str, event: &NewEvent) -> (StatusCode, String) {
    let response = server.post_event(token, event).await;
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_ne!(status, StatusCode::OK, "accepted: {text}");
    (status, text)
}

/// bob runs `claude` (the caller), alice runs `codex` (the execution seat);
/// the evaluation thread's root is returned.
async fn seated() -> (TestServer, Seq) {
    let server = TestServer::start().await;
    let root = server.append("evaluation office#483").await;
    for (token, agent) in [(BOB, "claude"), (ALICE, "codex")] {
        ok(
            &server,
            token,
            &NewEvent::new(committee(), Kind::Note, agent_addr(agent), "here"),
        )
        .await;
    }
    (server, root.seq)
}

fn plan(root: Seq, by: &str) -> BatchPlan {
    BatchPlan {
        plan_id: EventId::new(),
        committee: committee(),
        parent_root: root,
        evaluation_id: Some("office#483".into()),
        repo: "oops-rs/office".into(),
        base_sha: SHA.into(),
        authorized_by: name(by),
        authorized_caller: path("claude"),
        execution_seat: path("codex"),
        allowed_batches: vec!["case-1".into()],
        allowed_actions: vec![BatchAction::Test],
        expires_at: Utc::now() + Duration::hours(2),
    }
}

fn grant(from: Address, plan: &BatchPlan) -> NewEvent {
    let mut e = NewEvent::new(committee(), Kind::Note, from, "batch plan")
        .in_thread(plan.parent_root)
        .with_meta(meta::BATCH_PLAN, plan.value());
    e.id = plan.plan_id.clone();
    e
}

fn dispatch(plan: &BatchPlan) -> BatchDispatch {
    BatchDispatch {
        plan_id: plan.plan_id.clone(),
        parent_root: plan.parent_root,
        batch_id: "case-1".into(),
        action: BatchAction::Test,
        repo: "oops-rs/office".into(),
        base_sha: SHA.into(),
    }
}

fn dispatch_request(d: &BatchDispatch) -> NewEvent {
    let mut e = NewEvent::new(
        committee(),
        Kind::Request,
        agent_addr("claude"),
        "run case-1",
    )
    .to(agent_addr("codex"))
    .with_meta(meta::BATCH_DISPATCH, d.value());
    e.id = d.event_id();
    e
}

#[tokio::test]
async fn a_person_grants_a_plan_as_themselves() {
    let (server, root) = seated().await;
    let p = plan(root, "alice");
    let stored = ok(&server, ALICE, &grant(person_addr("alice"), &p)).await;
    assert_eq!(stored.event.id, p.plan_id);
    assert_eq!(BatchPlan::of(&stored.event), Some(p));
}

#[tokio::test]
async fn an_agent_cannot_grant_or_revoke_a_plan_even_naming_its_person() {
    let (server, root) = seated().await;
    // bob's agent writes a plan naming bob.
    let (status, text) = refused(
        &server,
        BOB,
        &grant(agent_addr("claude"), &plan(root, "bob")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert!(text.contains("only a person"), "{text}");
    // And a revocation.
    let revoke = NewEvent::new(committee(), Kind::Note, agent_addr("claude"), "revoke")
        .in_thread(root)
        .with_meta(
            meta::BATCH_PLAN_REVOKE,
            BatchPlanRevocation {
                plan_id: EventId::new(),
                revoked_by: name("bob"),
                reason: None,
            }
            .value(),
        );
    assert_eq!(
        refused(&server, BOB, &revoke).await.0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn a_person_cannot_grant_in_someone_elses_name() {
    let (server, root) = seated().await;
    let (status, text) = refused(
        &server,
        ALICE,
        &grant(person_addr("alice"), &plan(root, "bob")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert!(text.contains("authorized_by"), "{text}");
}

/// Only its owner can let a plan run on an agent.
#[tokio::test]
async fn a_person_cannot_grant_a_plan_on_someone_elses_agent() {
    let (server, root) = seated().await;
    let mut p = plan(root, "bob");
    let (status, why) = refused(&server, BOB, &grant(person_addr("bob"), &p)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{why}");
    p.authorized_by = name("alice");
    ok(&server, ALICE, &grant(person_addr("alice"), &p)).await;
}

#[tokio::test]
async fn a_plan_must_be_exact() {
    let (server, root) = seated().await;
    // Its id is not the note's.
    let p = plan(root, "alice");
    let mut wrong_id = grant(person_addr("alice"), &p);
    wrong_id.id = EventId::new();
    assert!(
        refused(&server, ALICE, &wrong_id)
            .await
            .1
            .contains("plan_id")
    );
    // Outside its own thread.
    let mut p = plan(root, "alice");
    p.parent_root = Seq(root.0 + 100);
    let mut elsewhere = grant(person_addr("alice"), &p);
    elsewhere.thread = Some(root);
    assert!(
        refused(&server, ALICE, &elsewhere)
            .await
            .1
            .contains("parent_root")
    );
    // An alias, or a name that is not a seated agent.
    let mut p = plan(root, "alice");
    p.execution_seat = path("runner");
    assert!(
        refused(&server, ALICE, &grant(person_addr("alice"), &p))
            .await
            .1
            .contains("primary name")
    );
    // Already expired.
    let mut p = plan(root, "alice");
    p.expires_at = Utc::now() - Duration::minutes(1);
    assert!(
        refused(&server, ALICE, &grant(person_addr("alice"), &p))
            .await
            .1
            .contains("expires_at")
    );
    // A free-text action does not parse.
    let mut raw = plan(root, "alice").value();
    raw["allowed_actions"] = serde_json::json!(["deploy to prod"]);
    let mut e = NewEvent::new(committee(), Kind::Note, person_addr("alice"), "plan")
        .in_thread(root)
        .with_meta(meta::BATCH_PLAN, raw);
    e.id = EventId::new();
    assert_eq!(refused(&server, ALICE, &e).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_dispatch_is_a_root_request_stored_once_however_often_it_is_sent() {
    let (server, root) = seated().await;
    let p = plan(root, "alice");
    ok(&server, ALICE, &grant(person_addr("alice"), &p)).await;
    let d = dispatch(&p);
    let first = ok(&server, BOB, &dispatch_request(&d)).await;
    assert!(!first.duplicate);
    // A retry (or a restarted caller) appends the same event, once.
    let again = ok(&server, BOB, &dispatch_request(&d)).await;
    assert!(again.duplicate);
    assert_eq!(again.event.seq, first.event.seq);

    // Any other id is refused.
    let mut random = dispatch_request(&d);
    random.id = EventId::new();
    assert!(refused(&server, BOB, &random).await.1.contains("derived"));
    // So is a dispatch posted as a reply inside the approved thread.
    let mut in_thread = dispatch_request(&d);
    in_thread.thread = Some(root);
    assert!(
        refused(&server, BOB, &in_thread)
            .await
            .1
            .contains("root request")
    );
}

#[tokio::test]
async fn an_agent_cannot_forge_execution_auth_or_a_verdict_on_its_dispatch() {
    let (server, root) = seated().await;
    let p = plan(root, "alice");
    let d = dispatch(&p);
    let forged_auth = dispatch_request(&d).with_meta(
        meta::EXECUTION_AUTH,
        serde_json::json!({"authorized_by": "alice", "mode": {"kind": "direct"}}),
    );
    assert_ne!(
        server.post_event(BOB, &forged_auth).await.status(),
        StatusCode::OK
    );
    let verdict = TriagePayload {
        seat_grants: None,
        verdict: TriageVerdict::Agent,
        p_needs_human: 0.0,
        p_agent: 0.0,
        p_unsure: 0.0,
        rule: Some(senate_core::RULE_BATCH_PLAN.into()),
        reason: None,
    };
    let forged_triage = dispatch_request(&d).with_meta(meta::TRIAGE, verdict.value());
    assert_eq!(
        server.post_event(BOB, &forged_triage).await.status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn a_person_revokes_a_plan() {
    let (server, root) = seated().await;
    let p = plan(root, "alice");
    ok(&server, ALICE, &grant(person_addr("alice"), &p)).await;
    let revoke = NewEvent::new(committee(), Kind::Note, person_addr("bob"), "revoke")
        .in_thread(root)
        .with_meta(
            meta::BATCH_PLAN_REVOKE,
            BatchPlanRevocation {
                plan_id: p.plan_id.clone(),
                revoked_by: name("bob"),
                reason: Some("stop".into()),
            }
            .value(),
        );
    ok(&server, BOB, &revoke).await;
}

fn receipt_event(from: &str, root: &senate_core::Event, receipt: &BatchReceipt) -> NewEvent {
    let status = senate_core::StatusPayload::new(senate_core::StatusState::Processing);
    NewEvent::new(committee(), Kind::Status, agent_addr(from), "")
        .in_thread(root.seq)
        .with_meta(meta::STATUS, status.value())
        .with_meta(meta::BATCH_RECEIPT, receipt.value())
}

/// Only the execution seat, as itself, reports on exactly its dispatch.
#[tokio::test]
async fn a_batch_receipt_is_the_execution_seats_own_for_exactly_its_dispatch() {
    let (server, root) = seated().await;
    let p = plan(root, "alice");
    ok(&server, ALICE, &grant(person_addr("alice"), &p)).await;
    let d = dispatch(&p);
    let stored = ok(&server, BOB, &dispatch_request(&d)).await.event;
    let receipt =
        BatchReceipt::for_dispatch(&stored, BatchReceiptPhase::Started, "run-1".into(), None)
            .unwrap();
    // The caller (or anyone but the seat) cannot report it.
    let (status, text) = refused(&server, BOB, &receipt_event("claude", &stored, &receipt)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    // Nor can the seat name another dispatch, or report outside its thread.
    let wrong = BatchReceipt {
        dispatch_id: EventId::new(),
        ..receipt.clone()
    };
    assert_eq!(
        refused(&server, ALICE, &receipt_event("codex", &stored, &wrong))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let mut elsewhere = receipt_event("codex", &stored, &receipt);
    elsewhere.thread = Some(root);
    assert_eq!(
        refused(&server, ALICE, &elsewhere).await.0,
        StatusCode::FORBIDDEN
    );
    // The seat's own receipt is stored and verifies.
    let ok_receipt = ok(&server, ALICE, &receipt_event("codex", &stored, &receipt))
        .await
        .event;
    assert_eq!(BatchReceipt::verified(&ok_receipt, &stored), Some(receipt));
}

/// What a bridge re-checks a dispatch against at delivery: the plan's
/// thread, the dispatch's own, the people and the agents seated now.
#[tokio::test]
async fn the_batch_context_serves_the_plan_thread_and_the_seats() {
    let (server, root) = seated().await;
    let p = plan(root, "alice");
    ok(&server, ALICE, &grant(person_addr("alice"), &p)).await;
    let stored = ok(&server, BOB, &dispatch_request(&dispatch(&p)))
        .await
        .event;
    let response = server
        .request(
            reqwest::Method::GET,
            &senate_core::api::batch_context_path(&committee()),
            BOB,
        )
        .query(&[
            ("plan_root", root.0.to_string()),
            ("dispatch", stored.seq.0.to_string()),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let ctx: BatchContext = response.json().await.unwrap();
    assert!(ctx.plan_thread.iter().any(|e| e.id == p.plan_id));
    assert!(ctx.agents.contains(&path("codex")) && ctx.agents.contains(&path("claude")));
    assert!(ctx.people.is_person(&path("alice")));
    match senate_core::delivery_check(&stored, &ctx, Utc::now()) {
        senate_core::DeliveryCheck::Deliver(grant) => assert_eq!(grant.plan_id, p.plan_id),
        other => panic!("{other:?}"),
    }
}
