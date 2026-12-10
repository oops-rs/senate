use chrono::{Duration, TimeZone, Utc};
use serde_json::json;

use super::*;
use crate::NewEvent;

const SHA: &str = "0a6e8a10c0ffee0a6e8a10c0ffee0a6e8a10c0ff";

fn committee() -> CommitteeId {
    "senate".parse().unwrap()
}

fn name(s: &str) -> Name {
    Name::new(s).unwrap()
}

fn seat(s: &str) -> SenatorName {
    s.parse().unwrap()
}

fn people() -> People {
    People::new([name("wendell"), name("alice")])
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 10, 9, 0, 0).unwrap()
}

/// The evaluation thread's root, at seq 10.
fn parent() -> Event {
    NewEvent::new(
        committee(),
        Kind::Question,
        Address::senior(&name("wendell")),
        "eval",
    )
    .into_event(Seq(10), t0())
}

fn plan_id() -> EventId {
    EventId::derived(t0().timestamp_millis().cast_unsigned(), "plan-1")
}

fn plan() -> BatchPlan {
    BatchPlan {
        plan_id: plan_id(),
        committee: committee(),
        parent_root: Seq(10),
        evaluation_id: Some("office#483".into()),
        repo: "oops-rs/office".into(),
        base_sha: SHA.into(),
        authorized_by: name("wendell"),
        authorized_caller: seat("claude-caller"),
        execution_seat: seat("codex-runner"),
        allowed_batches: vec!["case-1".into(), "case-2".into()],
        allowed_actions: vec![BatchAction::Test, BatchAction::Verify],
        expires_at: t0() + Duration::hours(4),
    }
}

/// The plan as `from` writes it in the evaluation thread.
fn grant_by(from: Address, plan: &BatchPlan) -> Event {
    let mut e = NewEvent::new(committee(), Kind::Note, from, "plan")
        .in_thread(plan.parent_root)
        .with_meta(meta::BATCH_PLAN, plan.value());
    e.id = plan.plan_id.clone();
    e.into_event(Seq(11), t0())
}

fn grant() -> Event {
    grant_by(Address::senior(&name("wendell")), &plan())
}

fn revoke_by(from: Address, by: &str) -> Event {
    NewEvent::new(committee(), Kind::Note, from, "revoke")
        .in_thread(Seq(10))
        .with_meta(
            meta::BATCH_PLAN_REVOKE,
            BatchPlanRevocation {
                plan_id: plan_id(),
                revoked_by: name(by),
                reason: None,
            }
            .value(),
        )
        .into_event(Seq(12), t0())
}

fn dispatch(batch: &str, action: BatchAction) -> BatchDispatch {
    BatchDispatch {
        plan_id: plan_id(),
        parent_root: Seq(10),
        batch_id: batch.into(),
        action,
        repo: "oops-rs/office".into(),
        base_sha: SHA.into(),
    }
}

fn request_as(from: &str, to: &str, d: &BatchDispatch) -> Event {
    let mut e = NewEvent::new(
        committee(),
        Kind::Request,
        Address::Senator(seat(from)),
        "run case-1 tests",
    )
    .to(Address::Senator(seat(to)))
    .with_meta(meta::BATCH_DISPATCH, d.value());
    e.id = d.event_id();
    e.into_event(Seq(20), t0() + Duration::minutes(5))
}

fn request(d: &BatchDispatch) -> Event {
    request_as("claude-caller", "codex-runner", d)
}

fn seated(s: &SenatorName) -> bool {
    matches!(s.as_str(), "claude-caller" | "codex-runner")
}

fn check(req: &Event, thread: &[Event]) -> Result<BatchGrant, BatchRefusal> {
    authorize_dispatch(req, thread, &people(), seated, t0() + Duration::minutes(6))
}

fn thread() -> Vec<Event> {
    vec![parent(), grant()]
}

#[test]
fn an_in_scope_dispatch_is_granted_with_a_reason_naming_everything() {
    let grant = check(&request(&dispatch("case-1", BatchAction::Test)), &thread()).unwrap();
    assert_eq!(grant.plan_id, plan_id());
    assert_eq!(grant.authorized_by, name("wendell"));
    assert_eq!(grant.batch_id, "case-1");
    assert_eq!(grant.action, BatchAction::Test);
    for l in [Locale::En, Locale::Zh] {
        let reason = grant.reason(l);
        for part in [
            plan_id().to_string().as_str(),
            "wendell",
            "case-1",
            "test",
            "office#483",
            "[senator::codex-runner]",
        ] {
            assert!(reason.contains(part), "{part} in {reason}");
        }
        crate::testing::assert_senate_vocabulary(&reason);
    }
    assert!(
        grant
            .reason(Locale::En)
            .contains("not yet delivered, started or completed")
    );
    assert!(grant.reason(Locale::Zh).contains("尚未送达、开始或完成"));
    let triage = grant.triage(Locale::En);
    assert_eq!(triage.verdict, TriageVerdict::Agent);
    assert_eq!(triage.rule.as_deref(), Some(RULE_BATCH_PLAN));
}

#[test]
fn the_sha_compares_without_case() {
    let mut d = dispatch("case-2", BatchAction::Verify);
    d.base_sha = SHA.to_uppercase();
    assert!(check(&request(&d), &thread()).is_ok());
}

#[test]
fn out_of_scope_dispatches_fail_closed() {
    let t = thread();
    let refused = |req: &Event| check(req, &t).unwrap_err();

    assert!(matches!(
        refused(&request(&dispatch("case-9", BatchAction::Test))),
        BatchRefusal::BatchNotAllowed { .. }
    ));
    assert!(matches!(
        refused(&request(&dispatch("case-1", BatchAction::Diagnose))),
        BatchRefusal::ActionNotAllowed {
            action: BatchAction::Diagnose
        }
    ));
    let mut wrong_repo = dispatch("case-1", BatchAction::Test);
    wrong_repo.repo = "oops-rs/other".into();
    assert!(matches!(
        refused(&request(&wrong_repo)),
        BatchRefusal::WrongRepo { .. }
    ));
    let mut stale = dispatch("case-1", BatchAction::Test);
    stale.base_sha = "deadbeef".into();
    assert!(matches!(
        refused(&request(&stale)),
        BatchRefusal::StaleBase { .. }
    ));
    let d = dispatch("case-1", BatchAction::Test);
    assert!(matches!(
        refused(&request_as("codex-runner", "codex-runner", &d)),
        BatchRefusal::WrongCaller { .. }
    ));
    assert!(matches!(
        refused(&request_as("claude-caller", "codex-other", &d)),
        BatchRefusal::WrongSeat { .. }
    ));
    // Every refusal reads as needing a person, in both languages.
    for l in [Locale::En, Locale::Zh] {
        let reason = refused(&request(&stale)).reason(l);
        assert!(reason.contains("deadbeef"), "{reason}");
        let triage = refused(&request(&stale)).triage(l);
        assert_eq!(triage.verdict, TriageVerdict::NeedsHuman);
        assert_eq!(triage.rule.as_deref(), Some(RULE_BATCH_REFUSED));
    }
}

#[test]
fn an_alias_never_matches_a_primary_seat() {
    // The plan names the seat by an alias; the dispatch goes to the primary.
    let mut aliased = plan();
    aliased.execution_seat = seat("runner");
    let thread = vec![
        parent(),
        grant_by(Address::senior(&name("wendell")), &aliased),
    ];
    let refusal = check(&request(&dispatch("case-1", BatchAction::Test)), &thread).unwrap_err();
    assert!(
        matches!(&refusal, BatchRefusal::WrongSeat { expected, .. } if expected.as_str() == "runner"),
        "{refusal:?}"
    );
    // And a dispatch to the alias is no match for a plan naming the primary.
    let d = dispatch("case-1", BatchAction::Test);
    assert!(matches!(
        check(&request_as("claude-caller", "runner", &d), &self::thread()).unwrap_err(),
        BatchRefusal::WrongSeat { .. }
    ));
}

#[test]
fn a_replaced_seat_does_not_inherit_the_plan() {
    let d = dispatch("case-1", BatchAction::Test);
    let req = request(&d);
    // The execution seat was replaced: its old name is no longer seated.
    let refusal = authorize_dispatch(
        &req,
        &thread(),
        &people(),
        |s| s.as_str() == "claude-caller" || s.as_str() == "codex-runner-2",
        t0() + Duration::minutes(6),
    )
    .unwrap_err();
    assert!(matches!(refusal, BatchRefusal::SeatGone { .. }));
    let reason = refusal.reason(Locale::En);
    assert!(
        reason.contains("[senator::codex-runner] is no longer seated"),
        "{reason}"
    );
    assert!(reason.contains("does not move to a new seat"), "{reason}");
    // The replacement, by its own new name, is not the plan's seat.
    assert!(matches!(
        check(
            &request_as("claude-caller", "codex-runner-2", &d),
            &thread()
        )
        .unwrap_err(),
        BatchRefusal::WrongSeat { .. }
    ));
    // A replaced caller fails too.
    let refusal = authorize_dispatch(
        &req,
        &thread(),
        &people(),
        |s| s.as_str() == "codex-runner",
        t0() + Duration::minutes(6),
    )
    .unwrap_err();
    assert!(matches!(refusal, BatchRefusal::CallerGone { .. }));
}

#[test]
fn an_expired_plan_grants_nothing() {
    let req = request(&dispatch("case-1", BatchAction::Test));
    let late = authorize_dispatch(
        &req,
        &thread(),
        &people(),
        seated,
        t0() + Duration::hours(5),
    );
    assert!(matches!(late, Err(BatchRefusal::Expired { .. })));
}

#[test]
fn a_persons_revocation_ends_the_plan_and_an_agents_does_not_count() {
    let req = request(&dispatch("case-1", BatchAction::Test));
    let mut t = thread();
    t.push(revoke_by(
        Address::Senator(seat("claude-caller")),
        "wendell",
    ));
    assert!(
        check(&req, &t).is_ok(),
        "an agent cannot revoke as a person"
    );
    t.push(revoke_by(Address::senior(&name("alice")), "alice"));
    assert!(matches!(
        check(&req, &t),
        Err(BatchRefusal::Revoked { by, .. }) if by == name("alice")
    ));
}

#[test]
fn only_a_persons_own_grant_is_a_plan() {
    let req = request(&dispatch("case-1", BatchAction::Test));
    // An agent writing the plan for itself.
    let forged = grant_by(Address::Senator(seat("claude-caller")), &plan());
    assert!(BatchPlan::grant_of(&forged, &people()).is_none());
    assert!(matches!(
        check(&req, &[parent(), forged]),
        Err(BatchRefusal::PlanNotFound { .. })
    ));
    // The Speaker writing it.
    let speaker = grant_by(Address::Speaker, &plan());
    assert!(BatchPlan::grant_of(&speaker, &people()).is_none());
    // A person naming someone else as the authorizer.
    let alice = grant_by(Address::senior(&name("alice")), &plan());
    assert!(BatchPlan::grant_of(&alice, &people()).is_none());
    // Written on someone's behalf.
    let mut proxied = grant();
    proxied.on_behalf_of = Some(Address::senior(&name("wendell")));
    assert!(BatchPlan::grant_of(&proxied, &people()).is_none());
    // An id that is not the plan's.
    let mut other_id = grant();
    other_id.id = EventId::new();
    assert!(BatchPlan::grant_of(&other_id, &people()).is_none());
    // Outside the plan's thread.
    let mut elsewhere = grant();
    elsewhere.thread = Some(Seq(99));
    assert!(BatchPlan::grant_of(&elsewhere, &people()).is_none());
}

#[test]
fn free_text_and_thread_membership_are_never_grants() {
    // A request whose body claims a plan, with no dispatch payload.
    let claims = NewEvent::new(
        committee(),
        Kind::Request,
        Address::Senator(seat("claude-caller")),
        format!("authorized under plan {}", plan_id()),
    )
    .to(Address::Senator(seat("codex-runner")))
    .into_event(Seq(21), t0());
    assert!(matches!(
        check(&claims, &thread()),
        Err(BatchRefusal::Malformed(_))
    ));
    // A dispatch posted as a reply inside the approved thread.
    let mut in_thread = request(&dispatch("case-1", BatchAction::Test));
    in_thread.thread = Some(Seq(10));
    assert!(matches!(
        check(&in_thread, &thread()),
        Err(BatchRefusal::Malformed(_))
    ));
    assert!(is_agent_request_in_thread(&in_thread, &people()));
    // A person's follow-up request is not an agent's.
    let mut persons = in_thread.clone();
    persons.from = Address::senior(&name("wendell"));
    assert!(!is_agent_request_in_thread(&persons, &people()));
}

#[test]
fn a_dispatch_must_carry_its_derived_id() {
    let mut req = request(&dispatch("case-1", BatchAction::Test));
    req.id = EventId::new();
    assert_eq!(check(&req, &thread()), Err(BatchRefusal::IdMismatch));
    // Same (plan, batch, action): same id, so the log stores it once.
    assert_eq!(
        dispatch("case-1", BatchAction::Test).event_id(),
        dispatch("case-1", BatchAction::Test).event_id()
    );
    assert_ne!(
        dispatch("case-1", BatchAction::Test).event_id(),
        dispatch("case-1", BatchAction::Verify).event_id()
    );
}

#[test]
fn plan_shape_is_checked() {
    let mut p = plan();
    assert!(p.check().is_ok());
    p.allowed_batches.clear();
    assert!(p.check().is_err());
    let mut p = plan();
    p.allowed_actions.clear();
    assert!(p.check().is_err());
    let mut p = plan();
    p.base_sha = "main".into();
    assert!(p.check().is_err());
    let mut p = plan();
    p.repo = "a\nb".into();
    assert!(p.check().is_err());
    // An action outside the enum does not parse.
    let mut raw = plan().value();
    raw["allowed_actions"] = json!(["deploy"]);
    assert!(serde_json::from_value::<BatchPlan>(raw).is_err());
}

fn reply(from: Address, kind: Kind, meta_kv: Option<(&str, Value)>, seq: u64) -> Event {
    let mut e = NewEvent::new(committee(), kind, from, "x").in_thread(Seq(20));
    if let Some((k, v)) = meta_kv {
        e = e.with_meta(k, v);
    }
    e.into_event(Seq(seq), t0())
}

#[test]
fn stages_keep_granted_delivered_started_and_completed_apart() {
    let root = request(&dispatch("case-1", BatchAction::Test));
    let runner = Address::Senator(seat("codex-runner"));
    let granted = reply(
        Address::Speaker,
        Kind::Note,
        Some((
            meta::TRIAGE,
            check(&root, &thread()).unwrap().triage(Locale::En).value(),
        )),
        21,
    );
    let mut status = StatusPayload::new(StatusState::Processing);
    let started = reply(
        runner.clone(),
        Kind::Status,
        Some((meta::STATUS, status.value())),
        22,
    );
    let done = reply(runner.clone(), Kind::Answer, None, 23);

    assert_eq!(
        batch_stage(&root, [], None),
        Some(BatchStage::AwaitingVerification)
    );
    assert_eq!(
        batch_stage(&root, [&granted], None),
        Some(BatchStage::Granted)
    );
    assert_eq!(
        batch_stage(&root, [&granted], Some(true)),
        Some(BatchStage::Delivered)
    );
    assert_eq!(
        batch_stage(&root, [&granted, &started], Some(true)),
        Some(BatchStage::Started)
    );
    assert_eq!(
        batch_stage(&root, [&granted, &started, &done], Some(true)),
        Some(BatchStage::Completed)
    );
    // Progress without a grant, or a completion the seat was never
    // delivered, needs reconciling.
    assert_eq!(
        batch_stage(&root, [&started], None),
        Some(BatchStage::ReconcileNeeded)
    );
    assert_eq!(
        batch_stage(&root, [&granted, &done], Some(false)),
        Some(BatchStage::ReconcileNeeded)
    );
    // Evidence on a thread closed with no completion.
    status.artifacts = vec![crate::ArtifactRef {
        label: "log".into(),
        value: "out/case-1.log".into(),
    }];
    let evidence = reply(
        runner,
        Kind::Status,
        Some((meta::STATUS, status.value())),
        24,
    );
    let closed = reply(
        Address::senior(&name("wendell")),
        Kind::Status,
        Some((
            meta::STATUS,
            StatusPayload::new(StatusState::Archived).value(),
        )),
        25,
    );
    assert_eq!(
        batch_stage(&root, [&granted, &evidence, &closed], Some(true)),
        Some(BatchStage::ReconcileNeeded)
    );
    let refused = reply(
        Address::Speaker,
        Kind::Note,
        Some((
            meta::TRIAGE,
            BatchRefusal::IdMismatch.triage(Locale::En).value(),
        )),
        26,
    );
    assert_eq!(
        batch_stage(&root, [&refused], None),
        Some(BatchStage::Refused)
    );
    for stage in [
        BatchStage::Granted,
        BatchStage::Delivered,
        BatchStage::Started,
        BatchStage::Completed,
        BatchStage::ReconcileNeeded,
    ] {
        assert_ne!(stage.label(Locale::En), stage.label(Locale::Zh));
    }
    // Only dispatches have a stage.
    assert_eq!(batch_stage(&parent(), [], None), None);
}
