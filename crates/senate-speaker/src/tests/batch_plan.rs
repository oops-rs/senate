//! Batch dispatches under a person's plan: the Speaker's deterministic scope
//! check grants an in-scope dispatch without asking the model, and parks
//! anything out of scope on a person with the reason.

use senate_core::hub::FixtureBackend as _;

use std::sync::Arc;

use chrono::{Duration, Utc};
use senate_core::{
    Address, BatchAction, BatchDispatch, BatchPlan, BatchPlanRevocation, Event, EventId, Kind,
    NewEvent, RULE_BATCH_PLAN, RULE_BATCH_REFUSED, Seq, StatusPayload, StatusState, TriagePayload,
    TriageVerdict, meta,
};

use super::hub::MemoryHub;
use super::rig::{GROUP, Rig, agent, bind_event, name, path, refund, roster, user};

const SHA: &str = "0a6e8a10c0ffee0a6e8a10c0ffee0a6e8a10c0ff";

/// alice's `claude` dispatches to bob's `copilot`; returns the hub and the
/// evaluation thread's root.
async fn hub_with_eval() -> (Arc<MemoryHub>, Seq) {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP))
        .await
        .expect("bind");
    hub.connect(&refund(), &path("claude"));
    hub.connect(&refund(), &path("copilot"));
    let root = hub
        .append(NewEvent::new(
            refund(),
            Kind::Note,
            user("alice"),
            "evaluation office#483",
        ))
        .await
        .expect("root")
        .event;
    (hub, root.seq)
}

fn plan(root: Seq) -> BatchPlan {
    BatchPlan {
        plan_id: EventId::new(),
        committee: refund(),
        parent_root: root,
        evaluation_id: Some("office#483".into()),
        repo: "oops-rs/office".into(),
        base_sha: SHA.into(),
        authorized_by: name("bob"),
        authorized_caller: path("claude"),
        execution_seat: path("copilot"),
        allowed_batches: vec!["case-1".into(), "case-2".into()],
        allowed_actions: vec![BatchAction::Test],
        expires_at: Utc::now() + Duration::hours(2),
    }
}

fn grant(from: Address, plan: &BatchPlan) -> NewEvent {
    let mut e = NewEvent::new(refund(), Kind::Note, from, "batch plan")
        .in_thread(plan.parent_root)
        .with_meta(meta::BATCH_PLAN, plan.value());
    e.id = plan.plan_id.clone();
    e
}

fn dispatch(plan: &BatchPlan, batch: &str) -> NewEvent {
    let d = BatchDispatch {
        plan_id: plan.plan_id.clone(),
        parent_root: plan.parent_root,
        batch_id: batch.into(),
        action: BatchAction::Test,
        repo: "oops-rs/office".into(),
        base_sha: SHA.into(),
    };
    let mut e = NewEvent::new(refund(), Kind::Request, agent("alice"), "run the batch")
        .to(agent("bob"))
        .with_meta(meta::BATCH_DISPATCH, d.value());
    e.id = d.event_id();
    e
}

fn verdicts(events: &[Event], root: Seq) -> Vec<TriagePayload> {
    events
        .iter()
        .filter(|e| e.thread == Some(root) && e.from == Address::Speaker && e.kind == Kind::Note)
        .filter_map(TriagePayload::of)
        .collect()
}

fn parked(events: &[Event], root: Seq) -> Vec<StatusPayload> {
    events
        .iter()
        .filter(|e| e.thread == Some(root) && e.from == Address::Speaker)
        .filter_map(StatusPayload::of)
        .collect()
}

#[tokio::test]
async fn an_in_scope_dispatch_is_granted_by_rule_once_across_retries_and_restarts() {
    let (hub, root) = hub_with_eval().await;
    let p = plan(root);
    hub.append(grant(user("bob"), &p)).await.unwrap();
    let rig = Rig::start(hub.clone()).await;
    let sent = rig.append(dispatch(&p, "case-1")).await;
    rig.settle().await;

    assert!(rig.brain.triage_inputs().is_empty(), "never the model's");
    let events = rig.hub.events(&refund());
    let notes = verdicts(&events, sent.seq);
    assert_eq!(notes.len(), 1, "{events:#?}");
    assert_eq!(notes[0].verdict, TriageVerdict::Agent);
    assert_eq!(notes[0].rule.as_deref(), Some(RULE_BATCH_PLAN));
    let note = events
        .iter()
        .find(|e| e.thread == Some(sent.seq) && TriagePayload::of(e).is_some())
        .unwrap();
    for part in [
        p.plan_id.to_string().as_str(),
        "bob",
        "case-1",
        "test",
        "[senator::copilot]",
    ] {
        assert!(note.body.contains(part), "{part} in {}", note.body);
    }
    assert!(note.body.contains("尚未送达、开始或完成"), "{}", note.body);
    assert!(parked(&events, sent.seq).is_empty(), "not parked");

    // The caller retries: the same id, stored once, judged once.
    let again = rig.hub.append(dispatch(&p, "case-1")).await.unwrap();
    assert!(again.duplicate);
    rig.settle().await;
    // A restarted Speaker reads the logged verdict instead of judging again.
    rig.stop().await;
    let rig = Rig::start(hub).await;
    rig.settle().await;
    let events = rig.hub.events(&refund());
    assert_eq!(verdicts(&events, sent.seq).len(), 1, "{events:#?}");
    let dispatches = events
        .iter()
        .filter(|e| senate_core::is_dispatch(e))
        .count();
    assert_eq!(dispatches, 1);
}

/// The one verdict on `sent`, which must be a refusal parked on bob (who
/// runs the execution seat), with a reason containing `why`.
fn assert_refused(events: &[Event], sent: Seq, why: &str) {
    let notes = verdicts(events, sent);
    assert_eq!(notes.len(), 1, "{events:#?}");
    assert_eq!(notes[0].verdict, TriageVerdict::NeedsHuman);
    assert_eq!(notes[0].rule.as_deref(), Some(RULE_BATCH_REFUSED));
    let reason = notes[0].reason.as_deref().unwrap_or_default();
    assert!(reason.contains(why), "{why} in {reason}");
    let parked = parked(events, sent);
    assert_eq!(parked.len(), 1, "parked on a person");
    assert_eq!(parked[0].state, StatusState::Suspended);
    assert_eq!(parked[0].escalated_to, Some(name("bob")));
}

#[tokio::test]
async fn a_batch_outside_the_allowlist_goes_to_a_person() {
    let (hub, root) = hub_with_eval().await;
    let p = plan(root);
    hub.append(grant(user("bob"), &p)).await.unwrap();
    let rig = Rig::start(hub).await;
    let sent = rig.append(dispatch(&p, "case-9")).await;
    rig.settle().await;
    assert_refused(&rig.hub.events(&refund()), sent.seq, "case-9");
    assert!(rig.brain.triage_inputs().is_empty());
}

#[tokio::test]
async fn a_revoked_plan_grants_nothing() {
    let (hub, root) = hub_with_eval().await;
    let p = plan(root);
    hub.append(grant(user("bob"), &p)).await.unwrap();
    hub.append(
        NewEvent::new(refund(), Kind::Note, user("alice"), "revoke")
            .in_thread(root)
            .with_meta(
                meta::BATCH_PLAN_REVOKE,
                BatchPlanRevocation {
                    plan_id: p.plan_id.clone(),
                    revoked_by: name("alice"),
                    reason: None,
                }
                .value(),
            ),
    )
    .await
    .unwrap();
    let rig = Rig::start(hub).await;
    let sent = rig.append(dispatch(&p, "case-1")).await;
    rig.settle().await;
    assert_refused(&rig.hub.events(&refund()), sent.seq, "撤销");
}

#[tokio::test]
async fn an_expired_plan_grants_nothing() {
    let (hub, root) = hub_with_eval().await;
    let mut p = plan(root);
    p.expires_at = Utc::now() - Duration::seconds(1);
    hub.append(grant(user("bob"), &p)).await.unwrap();
    let rig = Rig::start(hub).await;
    let sent = rig.append(dispatch(&p, "case-1")).await;
    rig.settle().await;
    assert_refused(&rig.hub.events(&refund()), sent.seq, "过期");
}

#[tokio::test]
async fn a_replaced_execution_seat_does_not_inherit_the_plan() {
    let (hub, root) = hub_with_eval().await;
    let p = plan(root);
    hub.append(grant(user("bob"), &p)).await.unwrap();
    // copilot was replaced: unseated, its successor seated under a new name.
    let mut r = roster();
    r.unseat(&path("copilot"));
    r.seat(path("copilot-2"), &name("bob")).unwrap();
    hub.set_roster(r);
    let rig = Rig::start(hub).await;
    let sent = rig.append(dispatch(&p, "case-1")).await;
    rig.settle().await;
    let events = rig.hub.events(&refund());
    let notes = verdicts(&events, sent.seq);
    assert_eq!(notes.len(), 1, "{events:#?}");
    assert_eq!(notes[0].verdict, TriageVerdict::NeedsHuman);
    let reason = notes[0].reason.as_deref().unwrap_or_default();
    assert!(reason.contains("[senator::copilot] 已不在席"), "{reason}");
    assert!(reason.contains("不会转给新席位"), "{reason}");
}

#[tokio::test]
async fn an_agents_self_granted_plan_is_no_plan() {
    let (hub, root) = hub_with_eval().await;
    let p = plan(root);
    // The caller writes the plan itself (the server refuses this; a reader
    // holds the log to it too).
    hub.append(grant(agent("alice"), &p)).await.unwrap();
    let rig = Rig::start(hub).await;
    let sent = rig.append(dispatch(&p, "case-1")).await;
    rig.settle().await;
    assert_refused(&rig.hub.events(&refund()), sent.seq, "找不到");
}

#[tokio::test]
async fn an_ordinary_agent_request_still_goes_to_the_person() {
    let (hub, root) = hub_with_eval().await;
    let p = plan(root);
    hub.append(grant(user("bob"), &p)).await.unwrap();
    let rig = Rig::start(hub).await;
    // No dispatch payload: the body's claim of a plan is no grant.
    let sent = rig
        .append(
            NewEvent::new(
                refund(),
                Kind::Request,
                agent("alice"),
                format!("run case-1 under plan {}", p.plan_id),
            )
            .to(agent("bob")),
        )
        .await;
    rig.settle().await;
    let events = rig.hub.events(&refund());
    let notes = verdicts(&events, sent.seq);
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].verdict, TriageVerdict::NeedsHuman);
    assert_eq!(notes[0].rule.as_deref(), Some("request"));
}

#[tokio::test]
async fn a_request_posted_inside_a_granted_thread_gets_no_verdict_of_its_own() {
    let (hub, root) = hub_with_eval().await;
    let p = plan(root);
    hub.append(grant(user("bob"), &p)).await.unwrap();
    let rig = Rig::start(hub).await;
    let sent = rig.append(dispatch(&p, "case-1")).await;
    rig.settle().await;
    // The caller follows up inside the granted dispatch's thread asking
    // for more: the Speaker does not grant it anything.
    let follow = rig
        .append(
            NewEvent::new(refund(), Kind::Request, agent("alice"), "also deploy it")
                .in_thread(sent.seq)
                .to(agent("bob")),
        )
        .await;
    rig.settle().await;
    let events = rig.hub.events(&refund());
    assert!(
        events
            .iter()
            .filter(|e| e.thread == Some(follow.seq))
            .all(|e| TriagePayload::of(e).is_none()),
        "{events:#?}"
    );
    assert_eq!(verdicts(&events, sent.seq).len(), 1);
    assert!(senate_core::is_agent_request_in_thread(
        &follow,
        &senate_core::People::new([name("alice"), name("bob"), name("pm")])
    ));
}
