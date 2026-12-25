//! Server-owned deterministic root triage (zero Built-in session) and dynamic
//! `Me::triaged` capability / desk priority resolution.

#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::Arc;

use chrono::{Duration, Utc};
use common::*;
use reqwest::{Method, StatusCode};
use senate_core::api::{AppendResponse, CALLER_COMMITTEE_HEADER, Me, ThreadsPage};
use senate_core::task::WatchdogPhase;
use senate_core::{
    Address, BatchAction, BatchContext, BatchDispatch, BatchPlan, BatchPlanRevocation, BatchStage,
    Event, EventId, Kind, NewEvent, Principal, PrincipalKind, RULE_BATCH_PLAN, RULE_BATCH_REFUSED,
    RULE_OWN_AGENT, RULE_REQUEST, RULE_SEAT_GRANT, SeatGrant, SeatGrantRevocation, Seq,
    StatusPayload, StatusState, TriagePayload, TriageVerdict, meta,
};
use senate_log::{LogStore, MemoryStore};
use senate_server::{Server, ServerConfig, TokenConfig, WatchdogConfig};
use serde_json::json;

const SHA: &str = "0a6e8a10c0ffee0a6e8a10c0ffee0a6e8a10c0ff";
const OPS_TOKEN: &str = "ops-team-token";
const SVC_TOKEN: &str = "svc-token";

async fn start_server(
    store: Arc<dyn LogStore>,
    built_in: Option<&str>,
    configure: impl FnOnce(&mut ServerConfig),
) -> TestServer {
    let mut config = ServerConfig::new(roster(), tokens());
    config.watchdog.enabled = false;
    configure(&mut config);
    let running = Server::builder(config, store)
        .with_administration(sins::Administration::ServicesAndGovernance)
        .built_in_session(built_in.map(path))
        .start()
        .await
        .unwrap();
    TestServer {
        running,
        client: reqwest::Client::new(),
    }
}

async fn post_ok(server: &TestServer, token: &str, event: &NewEvent) -> Event {
    let resp = server.post_event(token, event).await;
    let status = resp.status();
    let text = resp.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{text}");
    serde_json::from_str::<AppendResponse>(&text).unwrap().event
}

async fn get_me(server: &TestServer, token: &str, caller_committee: Option<&str>) -> Me {
    let mut req = server.request(Method::GET, "/v1/me", token);
    if let Some(c) = caller_committee {
        req = req.header(CALLER_COMMITTEE_HEADER, c);
    }
    let resp = req.send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    resp.json().await.unwrap()
}

async fn thread_events(server: &TestServer, root: Seq) -> Vec<Event> {
    server
        .running
        .admin()
        .expect("test host administration")
        .thread(&committee(), root)
        .await
        .unwrap()
}

fn speaker_verdicts(events: &[Event], root: Seq) -> Vec<TriagePayload> {
    events
        .iter()
        .filter(|e| e.thread == Some(root) && e.from == Address::Speaker && e.kind == Kind::Note)
        .filter_map(TriagePayload::of)
        .collect()
}

fn speaker_statuses(events: &[Event], root: Seq) -> Vec<StatusPayload> {
    events
        .iter()
        .filter(|e| e.thread == Some(root) && e.from == Address::Speaker && e.kind == Kind::Status)
        .filter_map(StatusPayload::of)
        .collect()
}

#[tokio::test]
async fn zero_built_in_own_agent_and_team_principal_requests() {
    let server = start_server(Arc::new(MemoryStore::new()), None, |c| {
        c.roster.speaker = Some("senator::alice".parse().unwrap());
        c.roster
            .principals
            .push(Principal::of_kind(name("ops"), PrincipalKind::Team));
        c.tokens
            .push(TokenConfig::with_token(name("ops"), OPS_TOKEN));
        c.roster.agents.push(seated("codex", "alice"));
        c.roster.agents.push(seated("ops-bot", "ops"));
    })
    .await;

    assert!(!get_me(&server, ALICE, None).await.triaged);

    // 1. Human principal -> own agent request gets immediate own_agent verdict.
    let own = post_ok(
        &server,
        ALICE,
        &NewEvent::new(
            committee(),
            Kind::Request,
            person_addr("alice"),
            "refactor handler",
        )
        .to(agent_addr("codex")),
    )
    .await;
    let own_thread = thread_events(&server, own.seq).await;
    let own_verdicts = speaker_verdicts(&own_thread, own.seq);
    assert_eq!(own_verdicts.len(), 1, "{own_thread:#?}");
    assert_eq!(own_verdicts[0].verdict, TriageVerdict::Agent);
    assert_eq!(own_verdicts[0].rule.as_deref(), Some(RULE_OWN_AGENT));
    assert!(speaker_statuses(&own_thread, own.seq).is_empty());

    // 2. Team principal -> its agent request fails closed to NeedsHuman + parked on owner.
    let team_req = post_ok(
        &server,
        OPS_TOKEN,
        &NewEvent::new(
            committee(),
            Kind::Request,
            person_addr("ops"),
            "rotate staging token",
        )
        .to(agent_addr("ops-bot")),
    )
    .await;
    let team_thread = thread_events(&server, team_req.seq).await;
    let team_verdicts = speaker_verdicts(&team_thread, team_req.seq);
    assert_eq!(team_verdicts.len(), 1, "{team_thread:#?}");
    assert_eq!(team_verdicts[0].verdict, TriageVerdict::NeedsHuman);
    assert_eq!(team_verdicts[0].rule.as_deref(), Some(RULE_REQUEST));
    let parked = speaker_statuses(&team_thread, team_req.seq);
    assert_eq!(parked.len(), 1, "{team_thread:#?}");
    assert_eq!(parked[0].state, StatusState::Suspended);
    assert_eq!(parked[0].escalated_to, Some(name("ops")));

    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn zero_built_in_seat_grant_and_revocation() {
    let server = start_server(Arc::new(MemoryStore::new()), None, |c| {
        c.roster.speaker = Some("senator::alice".parse().unwrap());
    })
    .await;

    // Seat codex on the committee under alice via heartbeat.
    assert_eq!(
        server.heartbeat(ALICE, "codex").await.status(),
        StatusCode::NO_CONTENT
    );

    // Without a grant, collaborator bob's request to codex is parked on alice.
    let before = post_ok(
        &server,
        BOB,
        &NewEvent::new(committee(), Kind::Request, person_addr("bob"), "step 0")
            .to(agent_addr("codex")),
    )
    .await;
    let before_thread = thread_events(&server, before.seq).await;
    assert_eq!(
        speaker_verdicts(&before_thread, before.seq)[0].verdict,
        TriageVerdict::NeedsHuman
    );
    assert_eq!(
        speaker_statuses(&before_thread, before.seq)[0].escalated_to,
        Some(name("alice"))
    );

    // Alice grants collaborator seat access on codex to bob.
    let grant = SeatGrant {
        committee: committee(),
        target_seat: path("codex"),
        granted_by: name("alice"),
        grantee: name("bob"),
        include_their_agents: false,
        expires_at: Some(Utc::now() + Duration::days(7)),
        note: Some("pair on refund-v2".into()),
    };
    let grant_event = post_ok(
        &server,
        ALICE,
        &NewEvent::new(committee(), Kind::Note, person_addr("alice"), "grant")
            .with_meta(meta::SEAT_GRANT, grant.value()),
    )
    .await;

    // With active SeatGrant, bob's request gets immediate Agent verdict (rule: "seat_grant").
    let during = post_ok(
        &server,
        BOB,
        &NewEvent::new(committee(), Kind::Request, person_addr("bob"), "step 1")
            .to(agent_addr("codex")),
    )
    .await;
    let during_thread = thread_events(&server, during.seq).await;
    let during_verdicts = speaker_verdicts(&during_thread, during.seq);
    assert_eq!(during_verdicts.len(), 1, "{during_thread:#?}");
    assert_eq!(during_verdicts[0].verdict, TriageVerdict::Agent);
    assert_eq!(during_verdicts[0].rule.as_deref(), Some(RULE_SEAT_GRANT));
    assert!(speaker_statuses(&during_thread, during.seq).is_empty());

    // Alice revokes the SeatGrant; next request from bob is parked again.
    let revoke = SeatGrantRevocation {
        grant_id: grant_event.id,
        reason: Some("finished".into()),
    };
    post_ok(
        &server,
        ALICE,
        &NewEvent::new(committee(), Kind::Note, person_addr("alice"), "revoke")
            .with_meta(meta::SEAT_GRANT_REVOKE, revoke.value()),
    )
    .await;

    let after = post_ok(
        &server,
        BOB,
        &NewEvent::new(committee(), Kind::Request, person_addr("bob"), "step 2")
            .to(agent_addr("codex")),
    )
    .await;
    let after_thread = thread_events(&server, after.seq).await;
    let after_verdicts = speaker_verdicts(&after_thread, after.seq);
    assert_eq!(after_verdicts.len(), 1);
    assert_eq!(after_verdicts[0].verdict, TriageVerdict::NeedsHuman);
    assert_eq!(after_verdicts[0].rule.as_deref(), Some(RULE_REQUEST));
    let parked = speaker_statuses(&after_thread, after.seq);
    assert_eq!(parked.len(), 1);
    assert_eq!(parked[0].state, StatusState::Suspended);
    assert_eq!(parked[0].escalated_to, Some(name("alice")));

    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn zero_built_in_batch_plan_granted_revoked_and_human_only_batch_context() {
    let server = start_server(Arc::new(MemoryStore::new()), None, |c| {
        c.roster.speaker = Some("senator::alice".parse().unwrap());
        c.roster
            .principals
            .push(Principal::of_kind(name("ops"), PrincipalKind::Team));
        c.roster
            .principals
            .push(Principal::of_kind(name("svc"), PrincipalKind::Service));
        c.tokens
            .push(TokenConfig::with_token(name("ops"), OPS_TOKEN));
        c.tokens
            .push(TokenConfig::with_token(name("svc"), SVC_TOKEN));
    })
    .await;

    let eval_root = server.append("evaluation office#500").await;
    for (token, agent) in [(BOB, "claude"), (ALICE, "codex")] {
        post_ok(
            &server,
            token,
            &NewEvent::new(committee(), Kind::Note, agent_addr(agent), "here"),
        )
        .await;
    }

    let plan = BatchPlan {
        plan_id: EventId::new(),
        committee: committee(),
        parent_root: eval_root.seq,
        evaluation_id: Some("office#500".into()),
        repo: "oops-rs/office".into(),
        base_sha: SHA.into(),
        authorized_by: name("alice"),
        authorized_caller: path("claude"),
        execution_seat: path("codex"),
        allowed_batches: vec!["case-1".into(), "case-2".into()],
        allowed_actions: vec![BatchAction::Test],
        expires_at: Utc::now() + Duration::hours(2),
    };
    let mut plan_note = NewEvent::new(committee(), Kind::Note, person_addr("alice"), "batch plan")
        .in_thread(plan.parent_root)
        .with_meta(meta::BATCH_PLAN, plan.value());
    plan_note.id = plan.plan_id.clone();
    post_ok(&server, ALICE, &plan_note).await;

    let make_dispatch = |batch_id: &str| {
        let d = BatchDispatch {
            plan_id: plan.plan_id.clone(),
            parent_root: plan.parent_root,
            batch_id: batch_id.into(),
            action: BatchAction::Test,
            repo: "oops-rs/office".into(),
            base_sha: SHA.into(),
        };
        let mut req = NewEvent::new(
            committee(),
            Kind::Request,
            agent_addr("claude"),
            format!("run {batch_id}"),
        )
        .to(agent_addr("codex"))
        .with_meta(meta::BATCH_DISPATCH, d.value());
        req.id = d.event_id();
        req
    };

    // 1. In-scope BatchDispatch is immediately granted with zero Built-in!
    let granted = post_ok(&server, BOB, &make_dispatch("case-1")).await;
    let granted_thread = thread_events(&server, granted.seq).await;
    let verdicts = speaker_verdicts(&granted_thread, granted.seq);
    assert_eq!(verdicts.len(), 1, "{granted_thread:#?}");
    assert_eq!(verdicts[0].verdict, TriageVerdict::Agent);
    assert_eq!(verdicts[0].rule.as_deref(), Some(RULE_BATCH_PLAN));
    assert!(speaker_statuses(&granted_thread, granted.seq).is_empty());

    let page: ThreadsPage = server
        .request(
            Method::GET,
            &senate_core::api::threads_path(&committee()),
            ALICE,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let summary = page.threads.iter().find(|t| t.root == granted.seq).unwrap();
    assert_eq!(summary.triage, Some(TriageVerdict::Agent));
    assert_eq!(
        senate_core::batch_stage(
            &granted,
            &granted_thread,
            senate_core::BatchDelivery::Unknown
        ),
        Some(BatchStage::Granted)
    );

    // batch-context includes only human principals in `people` (excludes Team/Service).
    let ctx: BatchContext = server
        .request(
            Method::GET,
            &senate_core::api::batch_context_path(&committee()),
            BOB,
        )
        .query(&[
            ("plan_root", eval_root.seq.0.to_string()),
            ("dispatch", granted.seq.0.to_string()),
        ])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ctx.people.is_person(&path("alice")));
    assert!(!ctx.people.is_person(&path("ops")));
    assert!(!ctx.people.is_person(&path("svc")));
    assert!(matches!(
        senate_core::delivery_check(&granted, &ctx, Utc::now()),
        senate_core::DeliveryCheck::Deliver(_)
    ));

    // 2. Out-of-scope BatchDispatch gets NeedsHuman + parked on execution seat's owner.
    let out_of_scope = post_ok(&server, BOB, &make_dispatch("case-99")).await;
    let oos_thread = thread_events(&server, out_of_scope.seq).await;
    let oos_verdicts = speaker_verdicts(&oos_thread, out_of_scope.seq);
    assert_eq!(oos_verdicts.len(), 1);
    assert_eq!(oos_verdicts[0].verdict, TriageVerdict::NeedsHuman);
    assert_eq!(oos_verdicts[0].rule.as_deref(), Some(RULE_BATCH_REFUSED));
    let oos_parked = speaker_statuses(&oos_thread, out_of_scope.seq);
    assert_eq!(oos_parked.len(), 1);
    assert_eq!(oos_parked[0].state, StatusState::Suspended);
    assert_eq!(oos_parked[0].escalated_to, Some(name("alice")));

    // 3. Revoked BatchPlan -> subsequent listed batch is refused & parked!
    post_ok(
        &server,
        ALICE,
        &NewEvent::new(committee(), Kind::Note, person_addr("alice"), "revoke plan")
            .in_thread(eval_root.seq)
            .with_meta(
                meta::BATCH_PLAN_REVOKE,
                BatchPlanRevocation {
                    plan_id: plan.plan_id.clone(),
                    revoked_by: name("alice"),
                    reason: Some("stop batch".into()),
                }
                .value(),
            ),
    )
    .await;
    let after_revoke = post_ok(&server, BOB, &make_dispatch("case-2")).await;
    let rev_thread = thread_events(&server, after_revoke.seq).await;
    let rev_verdicts = speaker_verdicts(&rev_thread, after_revoke.seq);
    assert_eq!(rev_verdicts.len(), 1);
    assert_eq!(rev_verdicts[0].verdict, TriageVerdict::NeedsHuman);
    assert_eq!(rev_verdicts[0].rule.as_deref(), Some(RULE_BATCH_REFUSED));
    assert_eq!(
        speaker_statuses(&rev_thread, after_revoke.seq)[0].escalated_to,
        Some(name("alice"))
    );

    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn zero_built_in_cross_principal_question_and_watchdog_silent_request() {
    let server = start_server(Arc::new(MemoryStore::new()), None, |c| {
        c.roster.speaker = Some("senator::alice".parse().unwrap());
        c.roster.agents.push(seated("codex", "alice"));
        c.roster.agents.push(seated("claude", "bob"));
    })
    .await;

    assert!(!get_me(&server, BOB, Some("refund-v2")).await.triaged);
    let _codex_stream = server.stream_as(ALICE, Some("codex"), None, None).await;
    assert_eq!(
        server.heartbeat(ALICE, "codex").await.status(),
        StatusCode::NO_CONTENT
    );

    // Cross-principal Question in zero-Built-in mode: no triage block, Processing immediately.
    let q = post_ok(
        &server,
        BOB,
        &NewEvent::new(
            committee(),
            Kind::Question,
            agent_addr("claude"),
            "which header carries idempotency?",
        )
        .to(agent_addr("codex")),
    )
    .await;
    let q_thread = thread_events(&server, q.seq).await;
    assert_eq!(q_thread.len(), 1, "no triage note written without a model");
    let board = server
        .running
        .admin()
        .expect("test host administration")
        .tasks(&committee())
        .await
        .unwrap();
    let q_summary = board.get(q.seq).unwrap();
    assert_eq!(q_summary.triage, None);
    assert_eq!(q_summary.state, StatusState::Processing);

    // Deterministic own_agent Request is released with TriageVerdict::Agent, so
    // Watchdog detects SilentRequest once request_silent_secs elapses!
    let req = post_ok(
        &server,
        ALICE,
        &NewEvent::new(
            committee(),
            Kind::Request,
            person_addr("alice"),
            "implement idempotency header",
        )
        .to(agent_addr("codex")),
    )
    .await;
    let report = server
        .running
        .admin()
        .expect("test host administration")
        .run_watchdog(&WatchdogConfig::default(), Utc::now() + Duration::hours(2))
        .await
        .unwrap();
    assert_eq!(report.errors, Vec::new());
    assert_eq!(report.emitted.len(), 1, "{report:?}");
    assert_eq!(report.emitted[0].root, req.seq);
    assert_eq!(report.emitted[0].phase, WatchdogPhase::SilentRequest);
    assert_eq!(report.emitted[0].recipient, "senator::codex");

    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn startup_catch_up_triages_untriaged_roots_when_office_exists() {
    let store: Arc<dyn LogStore> = Arc::new(MemoryStore::new());

    // First boot without an office: inject a raw untriaged Request via low-level Hub::append
    // (simulating a crash between committing a root and writing its triage note).
    let server = start_server(store.clone(), None, |c| {
        c.roster.agents.push(seated("codex", "alice"));
        c.roster.agents.push(seated("claude", "bob"));
    })
    .await;
    let raw = server
        .running
        .admin()
        .expect("test host administration")
        .append(
            NewEvent::new(
                committee(),
                Kind::Request,
                agent_addr("claude"),
                "ship without triage",
            )
            .to(agent_addr("codex")),
        )
        .await
        .unwrap()
        .event;
    assert_eq!(thread_events(&server, raw.seq).await.len(), 1);
    server.running.shutdown().await.unwrap();

    // Restart with an office (and still zero Built-in): startup catch-up triages and parks it!
    let restarted = start_server(store, None, |c| {
        c.roster.speaker = Some("senator::alice".parse().unwrap());
        c.roster.agents.push(seated("codex", "alice"));
        c.roster.agents.push(seated("claude", "bob"));
    })
    .await;
    let recovered = thread_events(&restarted, raw.seq).await;
    let verdicts = speaker_verdicts(&recovered, raw.seq);
    assert_eq!(verdicts.len(), 1, "{recovered:#?}");
    assert_eq!(verdicts[0].verdict, TriageVerdict::NeedsHuman);
    assert_eq!(verdicts[0].rule.as_deref(), Some(RULE_REQUEST));
    let parked = speaker_statuses(&recovered, raw.seq);
    assert_eq!(parked.len(), 1);
    assert_eq!(parked[0].state, StatusState::Suspended);
    assert_eq!(parked[0].escalated_to, Some(name("alice")));

    restarted.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn dynamic_me_triaged_sticky_latch_duty_toggle_and_desk_priority() {
    // Alice presides; claude (external non-triaging desk secretary) is listed ahead of
    // the built-in session `secretary` on Alice's desk.
    let server = start_server(Arc::new(MemoryStore::new()), Some("secretary"), |c| {
        c.roster.speaker = Some("senator::alice".parse().unwrap());
        c.roster.agents.push(seated("claude", "alice"));
        c.roster.secretaries = [(path("alice"), vec![path("claude"), path("secretary")])]
            .into_iter()
            .collect();
    })
    .await;

    // Open an observer SSE stream and consume its initial SSE_OFFICE frame.
    let mut watcher = server.stream(ALICE, None, None).await;
    let initial_office = watcher.office().await.expect("initial office");
    assert_eq!(initial_office.desk, [path("claude"), path("secretary")]);

    // claude is offline, so Built-in is active on the desk -> Me.triaged == true.
    assert!(get_me(&server, BOB, None).await.triaged);
    assert!(get_me(&server, BOB, Some("refund-v2")).await.triaged);

    // 1. External non-triaging desk secretary ahead of Built-in connects on refund-v2:
    //    GET /v1/me with X-Senate-Caller-Committee returns triaged == false!
    let claude_stream = server.stream_as(ALICE, Some("claude"), None, None).await;
    assert!(!get_me(&server, BOB, Some("refund-v2")).await.triaged);
    assert!(
        get_me(&server, BOB, Some("other-committee")).await.triaged,
        "claude is only connected on refund-v2, so other-committee still falls through to Built-in"
    );
    assert!(
        !get_me(&server, BOB, None).await.triaged,
        "Senate-wide check sees claude connected ahead of Built-in"
    );

    // Declaring claude as an active external triager flips triaged to true and notifies SSE_OFFICE.
    server
        .running
        .admin()
        .expect("test host administration")
        .set_external_triager(path("claude"), true);
    let _ = watcher
        .office()
        .await
        .expect("office notified on external triager");
    assert!(get_me(&server, BOB, Some("refund-v2")).await.triaged);
    server
        .running
        .admin()
        .expect("test host administration")
        .set_external_triager(path("claude"), false);
    let _ = watcher
        .office()
        .await
        .expect("office notified on clearing external triager");
    assert!(!get_me(&server, BOB, Some("refund-v2")).await.triaged);

    // Disconnecting claude flips refund-v2 back to triaged == true!
    drop(claude_stream);
    eventually("claude disconnects and Built-in resumes triage", || async {
        get_me(&server, BOB, Some("refund-v2")).await.triaged
    })
    .await;
    assert!(get_me(&server, BOB, None).await.triaged);

    // 2. Disabling Duty::Triage on Built-in flips Me.triaged to false and emits SSE_OFFICE!
    server
        .running
        .admin()
        .expect("test host administration")
        .set_built_in_triage(false);
    assert!(!get_me(&server, BOB, None).await.triaged);
    assert!(!get_me(&server, BOB, Some("refund-v2")).await.triaged);
    let notified = watcher
        .office()
        .await
        .expect("SSE_OFFICE fired on triage off");
    assert_eq!(notified.desk, [path("claude"), path("secretary")]);

    server
        .running
        .admin()
        .expect("test host administration")
        .set_built_in_triage(true);
    assert!(get_me(&server, BOB, None).await.triaged);
    let _ = watcher
        .office()
        .await
        .expect("SSE_OFFICE fired on triage on");

    // 3. Removing Built-in from Speaker's desk via PUT /v1/secretaries/alice immediately
    //    flips Me.triaged to false (sticky startup latch bug fixed!).
    let put_resp = server
        .request(
            Method::PUT,
            &senate_core::api::secretaries_of_path(&path("alice")),
            ALICE,
        )
        .json(&json!({ "secretaries": ["claude"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_resp.status(), StatusCode::OK);
    let updated_office = watcher
        .office()
        .await
        .expect("SSE_OFFICE fired on desk update");
    assert_eq!(updated_office.desk, [path("claude")]);
    assert!(!get_me(&server, BOB, None).await.triaged);
    assert!(!get_me(&server, BOB, Some("refund-v2")).await.triaged);

    drop(watcher);
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn in_process_append_service_principal_grants_and_per_committee_triage_override() {
    use senate_core::api::SECRETARY_WORK_PATH;
    use senate_core::secretary_work::{
        IntelligentTaskGrant, IntelligentTaskKind, SecretaryWorkOp, SecretaryWorkRequest,
    };

    let server = start_server(Arc::new(MemoryStore::new()), Some("secretary"), |c| {
        c.roster.speaker = Some("senator::alice".parse().unwrap());
        c.roster
            .secretaries
            .insert(path("alice"), vec![path("secretary")]);
        c.roster
            .principals
            .push(Principal::of_kind(name("ci-svc"), PrincipalKind::Service));
        c.tokens
            .push(TokenConfig::with_token(name("ci-svc"), SVC_TOKEN));
        c.roster.agents.push(seated("alice-worker", "alice"));
        c.roster.agents.push(seated("svc-chair", "ci-svc"));
    })
    .await;

    // 1. `/v1/me` reports `person_kind == Service` for `ci-svc` and `Person` for `alice`.
    assert_eq!(
        get_me(&server, SVC_TOKEN, None).await.person_kind,
        PrincipalKind::Service
    );
    assert_eq!(
        get_me(&server, ALICE, None).await.person_kind,
        PrincipalKind::Person
    );
    // A header names both kinds; a person's body still omits it, as
    // older readers expect.
    for (token, kind) in [
        (SVC_TOKEN, PrincipalKind::Service),
        (ALICE, PrincipalKind::Person),
    ] {
        let resp = server
            .request(Method::GET, "/v1/me", token)
            .send()
            .await
            .unwrap();
        let named = resp.headers()[senate_core::api::PERSON_KIND_HEADER]
            .to_str()
            .unwrap();
        assert_eq!(senate_core::api::stated_person_kind(named), Some(kind));
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(
            body.get("person_kind").is_none(),
            kind.is_person(),
            "{body}"
        );
    }

    // 2. Direct in-process `Hub::append` of an ungranted cross-owner `Kind::Request`
    //    automatically runs `triage_deterministic_root` -> `NeedsHuman` (`RULE_REQUEST`)!
    let in_proc_req = server
        .running
        .admin()
        .expect("test host administration")
        .append(
            NewEvent::new(
                committee(),
                Kind::Request,
                agent_addr("svc-chair"),
                "in-process ungranted cross-owner request",
            )
            .to(agent_addr("alice-worker")),
        )
        .await
        .unwrap();
    let thread = thread_events(&server, in_proc_req.event.seq).await;
    let verdicts = speaker_verdicts(&thread, in_proc_req.event.seq);
    assert_eq!(verdicts.len(), 1);
    assert_eq!(verdicts[0].verdict, TriageVerdict::NeedsHuman);
    assert_eq!(verdicts[0].rule.as_deref(), Some(RULE_REQUEST));
    let statuses = speaker_statuses(&thread, in_proc_req.event.seq);
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].escalated_to, Some(name("alice")));

    // 3. Even if `svc-chair` chairs committee `ops`, `ci-svc` (`PrincipalKind::Service`)
    //    is strictly forbidden from calling `SetIntelligentGrant`!
    let ops = senate_core::CommitteeId::new("ops").unwrap();
    server
        .running
        .admin()
        .expect("test host administration")
        .set_chair(&ops, path("svc-chair"))
        .await
        .unwrap();
    let grant_resp = server
        .request(Method::POST, SECRETARY_WORK_PATH, SVC_TOKEN)
        .json(&SecretaryWorkRequest {
            actor: path("ci-svc"),
            principal: None,
            operation: SecretaryWorkOp::SetIntelligentGrant {
                worker: path("svc-chair"),
                grant: Some(IntelligentTaskGrant {
                    kinds: [IntelligentTaskKind::BriefTop].into_iter().collect(),
                    committees: Some([ops.clone()].into_iter().collect()),
                }),
            },
        })
        .send()
        .await
        .unwrap();
    assert_eq!(grant_resp.status(), StatusCode::FORBIDDEN);

    // 4. Per-committee `set_built_in_committee_triage(&ops, false)` sets `triaged == false`
    //    on `ops` while keeping global `/v1/me` `triaged == true`!
    assert!(get_me(&server, ALICE, Some("ops")).await.triaged);
    server
        .running
        .admin()
        .expect("test host administration")
        .set_built_in_committee_triage(&ops, false);
    assert!(!get_me(&server, ALICE, Some("ops")).await.triaged);
    assert!(get_me(&server, ALICE, None).await.triaged);
    assert!(get_me(&server, ALICE, Some("refund-v2")).await.triaged);

    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn startup_repairs_only_interrupted_deterministic_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("partial.db");
    let store = senate_log::SqliteStore::open(&db).await.unwrap();
    let root = |kind, person: &str| {
        NewEvent::new(committee(), kind, person_addr(person), "interrupted").to(agent_addr("codex"))
    };
    let needs_human = senate_core::ruled_triage(
        TriageVerdict::NeedsHuman,
        RULE_REQUEST,
        "owner approval".into(),
    );
    let reply = |kind| NewEvent::new(committee(), kind, person_addr("carol"), "handled");
    let status =
        |state| reply(Kind::Status).with_meta(meta::STATUS, StatusPayload::new(state).value());
    let mut interrupted = None;
    // Stop after the verdict but before the owner park. Other copies have
    // since been claimed, closed, answered or handled by a person.
    for later in [
        None,
        Some(status(StatusState::Processing)),
        Some(status(StatusState::Archived)),
        Some(reply(Kind::Answer)),
        Some(reply(Kind::Note)),
    ] {
        let seq = store
            .append(root(Kind::Request, "bob"))
            .await
            .unwrap()
            .event
            .seq;
        store
            .append(senate_core::triage_note_event(
                &committee(),
                seq,
                &needs_human,
                None,
                Default::default(),
            ))
            .await
            .unwrap();
        if let Some(reply) = later {
            store.append(reply.in_thread(seq)).await.unwrap();
        } else {
            interrupted = Some(seq);
        }
    }
    let interrupted = interrupted.unwrap();
    let own = store
        .append(root(Kind::Question, "carol"))
        .await
        .unwrap()
        .event
        .seq;
    store.append(root(Kind::Question, "alice")).await.unwrap();
    let before = store.head(&committee()).await.unwrap();
    drop(store);

    // Without a presiding office even the partial verdict is left alone.
    // On recovery the current owner determines both routing and own-agent.
    for presiding in [false, true, true] {
        // The last connection takes these away as it closes, which can be
        // after the shutdown. Until then nobody else may open the file.
        let sidecars = ["-wal", "-shm"].map(|end| dir.path().join(format!("partial.db{end}")));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while sidecars.iter().any(|file| file.exists()) {
            assert!(std::time::Instant::now() < deadline, "the log stays open");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let server = start_server(
            Arc::new(senate_log::SqliteStore::open(&db).await.unwrap()),
            None,
            |c| {
                if presiding {
                    c.roster.speaker = Some("senator::alice".parse().unwrap());
                }
                c.roster
                    .agents
                    .push(seated("codex", if presiding { "carol" } else { "alice" }));
            },
        )
        .await;
        let changes = server
            .running
            .admin()
            .expect("test host administration")
            .read(&committee(), before, 20)
            .await
            .unwrap();
        let parked = speaker_statuses(&changes, interrupted);
        let verdicts = speaker_verdicts(&changes, own);
        if presiding {
            assert_eq!((parked.len(), verdicts.len()), (1, 1), "{changes:#?}");
            assert_eq!(parked[0].state, StatusState::Suspended);
            assert_eq!(parked[0].escalated_to, Some(name("carol")));
            assert_eq!(verdicts[0].rule.as_deref(), Some(RULE_OWN_AGENT));
            assert_eq!(verdicts[0].verdict, TriageVerdict::Agent);
            assert_eq!(changes.len(), 2, "{changes:#?}");
        } else {
            assert!(changes.is_empty());
        }
        server.running.shutdown().await.unwrap();
    }
}
