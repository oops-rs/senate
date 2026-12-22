#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;
#[path = "support/work_call.rs"]
mod work_call;

use std::collections::BTreeSet;
use std::sync::Arc;

use common::*;
use reqwest::StatusCode;
use senate_core::secretary_work::{
    IntelligentTaskGrant, IntelligentTaskKind, IntelligentTaskState, IntelligentTaskSubmission,
    SecretaryWorkOp, SecretaryWorkReply,
};
use senate_core::{
    Address, CommitteeId, EventId, Kind, NewEvent, ProposalPayload, Seq, TriagePayload,
    TriageVerdict, is_provisional,
};
use senate_log::SqliteStore;
use senate_server::{NewIntelligentTask, ServerConfig};
use work_call::work_call;

const SEC1: &str = "sec-primary";
const SEC2: &str = "sec-backup";
const MEM_BOT: &str = "codex-mem-worker";
const UNAPPOINTED: &str = "unappointed-agent";

fn configure_without_builtin(config: &mut ServerConfig) {
    config.roster.speaker = Some("senator::alice".parse().unwrap());
    config
        .roster
        .secretaries
        .insert(path("alice"), vec![path(SEC1), path(SEC2)]);
    config.roster.agents = vec![
        seated(SEC1, "alice"),
        seated(SEC2, "alice"),
        seated(MEM_BOT, "alice"),
        seated(UNAPPOINTED, "alice"),
    ];
}

#[tokio::test]
async fn external_secretaries_execute_delegated_tasks_with_lease_failover_and_candidate_guards() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("senate.db");
    let server = TestServer::start_configured(
        Arc::new(SqliteStore::open(&db).await.unwrap()),
        configure_without_builtin,
    )
    .await;
    let orchard = CommitteeId::new("orchard").unwrap();

    // 1. Seed a question root and a discussion stretch without any Built-in session.
    let q_root = server
        .running
        .admin()
        .expect("test host administration")
        .append(
            NewEvent::new(
                orchard.clone(),
                Kind::Question,
                Address::senior(&name("bob")),
                "Where do we deploy?",
            )
            .to(Address::Speaker),
        )
        .await
        .unwrap();
    let note_a = server
        .running
        .admin()
        .expect("test host administration")
        .append(NewEvent::new(
            orchard.clone(),
            Kind::Note,
            Address::senior(&name("alice")),
            "Let's converge on regional canary rollouts.",
        ))
        .await
        .unwrap();

    // Enqueue RouteSelection, AgreementCheck, and OfflineCover tasks.
    let (route_task, _) = server
        .running
        .admin()
        .expect("test host administration")
        .enqueue_intelligent_task(NewIntelligentTask {
            id: EventId::new(),
            dedup_key: Some(format!("route:orchard:{}", q_root.event.seq)),
            supersede_prefix: None,
            kind: IntelligentTaskKind::RouteSelection,
            committee: orchard.clone(),
            thread: Some(q_root.event.seq),
            input_revision: Seq::ZERO,
            from_seq: q_root.event.seq,
            through_seq: q_root.event.seq,
            input_refs: vec![q_root.event.seq],
            payload: serde_json::json!({}),
        })
        .await
        .unwrap();
    // Duplicate dedup_key returns the same open task idempotently.
    let (dup_task, dup) = server
        .running
        .admin()
        .expect("test host administration")
        .enqueue_intelligent_task(NewIntelligentTask {
            id: EventId::new(),
            dedup_key: Some(format!("route:orchard:{}", q_root.event.seq)),
            supersede_prefix: None,
            kind: IntelligentTaskKind::RouteSelection,
            committee: orchard.clone(),
            thread: Some(q_root.event.seq),
            input_revision: Seq::ZERO,
            from_seq: q_root.event.seq,
            through_seq: q_root.event.seq,
            input_refs: vec![q_root.event.seq],
            payload: serde_json::json!({}),
        })
        .await
        .unwrap();
    assert!(dup);
    assert_eq!(dup_task.id, route_task.id);

    // Unappointed agent owned by alice is denied access.
    let denied = work_call(
        &server,
        ALICE,
        UNAPPOINTED,
        SecretaryWorkOp::ClaimIntelligentTask {
            task: route_task.id.clone(),
            id: EventId::new(),
            lease_secs: Some(30),
        },
    )
    .await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    // 2. SEC1 claims with a 1-second lease; competing SEC2 is blocked while active,
    // then takes over after lease expiry; SEC1's late submission fails closed!
    let claim1_resp = work_call(
        &server,
        ALICE,
        SEC1,
        SecretaryWorkOp::ClaimIntelligentTask {
            task: route_task.id.clone(),
            id: EventId::new(),
            lease_secs: Some(1),
        },
    )
    .await;
    assert_eq!(claim1_resp.status(), StatusCode::OK);
    let SecretaryWorkReply::IntelligentTaskSaved { task: claimed1, .. } =
        claim1_resp.json().await.unwrap()
    else {
        panic!("expected IntelligentTaskSaved");
    };
    assert_eq!(claimed1.state, IntelligentTaskState::Claimed);
    assert_eq!(claimed1.attempts, 1);

    let conflict = work_call(
        &server,
        ALICE,
        SEC2,
        SecretaryWorkOp::ClaimIntelligentTask {
            task: route_task.id.clone(),
            id: EventId::new(),
            lease_secs: Some(60),
        },
    )
    .await;
    assert_eq!(conflict.status(), StatusCode::CONFLICT);

    // Wait until the 1s lease has passed on the clock that judges it, the
    // wall clock, so SEC2 can take over on attempt 2. A monotonic sleep is
    // not enough where the wall clock steps back (a VM syncing its time).
    let lease_until = claimed1.claim.as_ref().expect("claimed").lease_until;
    while let Ok(left) =
        (lease_until - chrono::Utc::now() + chrono::Duration::milliseconds(50)).to_std()
    {
        tokio::time::sleep(left).await;
    }
    let claim2_resp = work_call(
        &server,
        ALICE,
        SEC2,
        SecretaryWorkOp::ClaimIntelligentTask {
            task: route_task.id.clone(),
            id: EventId::new(),
            lease_secs: Some(60),
        },
    )
    .await;
    assert_eq!(claim2_resp.status(), StatusCode::OK);
    let SecretaryWorkReply::IntelligentTaskSaved { task: claimed2, .. } =
        claim2_resp.json().await.unwrap()
    else {
        panic!("expected IntelligentTaskSaved");
    };
    assert_eq!(claimed2.attempts, 2);

    // Late submission from SEC1 (attempt 1) is rejected with 409 Conflict!
    let late = work_call(
        &server,
        ALICE,
        SEC1,
        SecretaryWorkOp::SubmitIntelligentTask {
            task: route_task.id.clone(),
            id: EventId::new(),
            attempt: 1,
            submission: IntelligentTaskSubmission::RouteSelection {
                targets: vec![path(SEC1)],
                reason: "stale route".into(),
            },
        },
    )
    .await;
    assert_eq!(late.status(), StatusCode::CONFLICT);

    // SEC2 submits idempotently (and replay with same op id produces zero duplicate events).
    let submit_op = EventId::new();
    for expected_dup in [false, true] {
        let ok = work_call(
            &server,
            ALICE,
            SEC2,
            SecretaryWorkOp::SubmitIntelligentTask {
                task: route_task.id.clone(),
                id: submit_op.clone(),
                attempt: 2,
                submission: IntelligentTaskSubmission::RouteSelection {
                    targets: vec![path(SEC1)],
                    reason: "Route deploy question to primary secretary".into(),
                },
            },
        )
        .await;
        assert_eq!(ok.status(), StatusCode::OK);
        let SecretaryWorkReply::IntelligentTaskSaved {
            task: done,
            duplicate,
        } = ok.json().await.unwrap()
        else {
            panic!("expected IntelligentTaskSaved");
        };
        assert_eq!(duplicate, expected_dup);
        assert_eq!(done.state, IntelligentTaskState::Completed);
        assert_eq!(done.completed_by, Some(path(SEC2)));
    }

    // 3. AgreementCheck rejects out-of-window refs and writes ONLY a candidate proposal
    // note (never a formal Decision!).
    let (agree_task, _) = server
        .running
        .admin()
        .expect("test host administration")
        .enqueue_intelligent_task(NewIntelligentTask {
            id: EventId::new(),
            dedup_key: Some("agree:orchard:2".into()),
            supersede_prefix: None,
            kind: IntelligentTaskKind::AgreementCheck,
            committee: orchard.clone(),
            thread: None,
            input_revision: Seq::ZERO,
            from_seq: q_root.event.seq,
            through_seq: note_a.event.seq,
            input_refs: vec![note_a.event.seq],
            payload: serde_json::json!({}),
        })
        .await
        .unwrap();
    work_call(
        &server,
        ALICE,
        SEC1,
        SecretaryWorkOp::ClaimIntelligentTask {
            task: agree_task.id.clone(),
            id: EventId::new(),
            lease_secs: Some(60),
        },
    )
    .await
    .error_for_status()
    .unwrap();
    // Out-of-window ref (q_root.event.seq was not in input_refs!) is rejected.
    let bad_refs = work_call(
        &server,
        ALICE,
        SEC1,
        SecretaryWorkOp::SubmitIntelligentTask {
            task: agree_task.id.clone(),
            id: EventId::new(),
            attempt: 1,
            submission: IntelligentTaskSubmission::AgreementCheck {
                summary: Some("Use regional canary rollouts".into()),
                refs: vec![q_root.event.seq],
            },
        },
    )
    .await;
    assert_eq!(bad_refs.status(), StatusCode::BAD_REQUEST);

    let good_agree = work_call(
        &server,
        ALICE,
        SEC1,
        SecretaryWorkOp::SubmitIntelligentTask {
            task: agree_task.id.clone(),
            id: EventId::new(),
            attempt: 1,
            submission: IntelligentTaskSubmission::AgreementCheck {
                summary: Some("Use regional canary rollouts".into()),
                refs: vec![note_a.event.seq],
            },
        },
    )
    .await;
    assert_eq!(good_agree.status(), StatusCode::OK);

    // OfflineCover writes ONLY a provisional answer, never closing human verification.
    let (cover_task, _) = server
        .running
        .admin()
        .expect("test host administration")
        .enqueue_intelligent_task(NewIntelligentTask {
            id: EventId::new(),
            dedup_key: Some(format!("cover:orchard:{}", q_root.event.seq)),
            supersede_prefix: None,
            kind: IntelligentTaskKind::OfflineCover,
            committee: orchard.clone(),
            thread: Some(q_root.event.seq),
            input_revision: Seq::ZERO,
            from_seq: q_root.event.seq,
            through_seq: q_root.event.seq,
            input_refs: vec![q_root.event.seq],
            payload: serde_json::json!({}),
        })
        .await
        .unwrap();
    work_call(
        &server,
        ALICE,
        SEC1,
        SecretaryWorkOp::ClaimIntelligentTask {
            task: cover_task.id.clone(),
            id: EventId::new(),
            lease_secs: Some(60),
        },
    )
    .await
    .error_for_status()
    .unwrap();
    work_call(
        &server,
        ALICE,
        SEC1,
        SecretaryWorkOp::SubmitIntelligentTask {
            task: cover_task.id.clone(),
            id: EventId::new(),
            attempt: 1,
            submission: IntelligentTaskSubmission::OfflineCover {
                answer: Some("Provisional: staging deploys run on eu-west.".into()),
            },
        },
    )
    .await
    .error_for_status()
    .unwrap();

    let all_events = server
        .running
        .admin()
        .expect("test host administration")
        .read(&orchard, Seq::ZERO, 50)
        .await
        .unwrap();
    assert!(
        all_events.iter().all(|e| e.kind != Kind::Decision),
        "AgreementCheck must never produce a formal Kind::Decision"
    );
    assert!(
        all_events
            .iter()
            .any(|e| ProposalPayload::of(e).is_some() && e.body == "Use regional canary rollouts"),
        "AgreementCheck produces a candidate proposal note"
    );
    assert!(
        all_events
            .iter()
            .any(|e| e.kind == Kind::Answer && is_provisional(e)),
        "OfflineCover produces a provisional answer"
    );

    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn scoped_memory_grant_confers_no_speaker_or_cross_committee_authority_and_revokes_on_submit()
{
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("senate.db");
    let store = Arc::new(SqliteStore::open(&db).await.unwrap());
    let server = TestServer::start_configured(store.clone(), configure_without_builtin).await;
    let orchard = CommitteeId::new("orchard").unwrap();
    let vault = CommitteeId::new("vault").unwrap();

    // Seed an untriaged agent-to-agent request (where bob owns the sender and alice owns target,
    // or deterministic triage parks/leaves or we test SemanticTriage task directly) and two committees.
    let e_orchard = server
        .running
        .admin()
        .expect("test host administration")
        .append(NewEvent::new(
            orchard.clone(),
            Kind::Note,
            Address::senior(&name("alice")),
            "Orchard release freeze starts Friday.",
        ))
        .await
        .unwrap();
    let e_vault = server
        .running
        .admin()
        .expect("test host administration")
        .append(NewEvent::new(
            vault.clone(),
            Kind::Note,
            Address::senior(&name("alice")),
            "Vault key rotation happens Sunday.",
        ))
        .await
        .unwrap();

    let (top_orchard, _) = server
        .running
        .admin()
        .expect("test host administration")
        .enqueue_intelligent_task(NewIntelligentTask {
            id: EventId::new(),
            dedup_key: Some("brief-top:orchard:1".into()),
            supersede_prefix: Some("brief-top:orchard:".into()),
            kind: IntelligentTaskKind::BriefTop,
            committee: orchard.clone(),
            thread: None,
            input_revision: Seq::ZERO,
            from_seq: e_orchard.event.seq,
            through_seq: e_orchard.event.seq,
            input_refs: vec![e_orchard.event.seq],
            payload: serde_json::json!({}),
        })
        .await
        .unwrap();
    let (top_vault, _) = server
        .running
        .admin()
        .expect("test host administration")
        .enqueue_intelligent_task(NewIntelligentTask {
            id: EventId::new(),
            dedup_key: Some("brief-top:vault:1".into()),
            supersede_prefix: Some("brief-top:vault:".into()),
            kind: IntelligentTaskKind::BriefTop,
            committee: vault.clone(),
            thread: None,
            input_revision: Seq::ZERO,
            from_seq: e_vault.event.seq,
            through_seq: e_vault.event.seq,
            input_refs: vec![e_vault.event.seq],
            payload: serde_json::json!({}),
        })
        .await
        .unwrap();
    let (triage_orchard, _) = server
        .running
        .admin()
        .expect("test host administration")
        .enqueue_intelligent_task(NewIntelligentTask {
            id: EventId::new(),
            dedup_key: Some("triage:orchard:99".into()),
            supersede_prefix: None,
            kind: IntelligentTaskKind::SemanticTriage,
            committee: orchard.clone(),
            thread: Some(e_orchard.event.seq),
            input_revision: Seq::ZERO,
            from_seq: e_orchard.event.seq,
            through_seq: e_orchard.event.seq,
            input_refs: vec![e_orchard.event.seq],
            payload: serde_json::json!({}),
        })
        .await
        .unwrap();

    // Even the human Speaker's personal team has no implicit task grant.
    server
        .request(
            reqwest::Method::PUT,
            &senate_core::api::secretary_session_path(&path("alice")),
            ALICE,
        )
        .json(&senate_core::secretary_work::SetSecretarySession {
            senator: path(MEM_BOT),
            appointed: true,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    server.running.shutdown().await.unwrap();
    let server = TestServer::start_configured(store.clone(), configure_without_builtin).await;
    let members = work_call(&server, ALICE, "alice", SecretaryWorkOp::Members)
        .await
        .json::<SecretaryWorkReply>()
        .await
        .unwrap();
    assert!(
        matches!(members, SecretaryWorkReply::Members {members,..} if members.contains(&path(MEM_BOT)))
    );
    let denied = work_call(
        &server,
        ALICE,
        MEM_BOT,
        SecretaryWorkOp::ClaimIntelligentTask {
            task: top_orchard.id.clone(),
            id: EventId::new(),
            lease_secs: None,
        },
    )
    .await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let error = denied.json::<senate_core::api::ApiError>().await.unwrap();
    assert_eq!(error.code, "forbidden");
    assert!(
        error.message.contains("SetIntelligentGrant"),
        "{}",
        error.message
    );

    // Agent cannot self-grant capabilities!
    let self_grant = work_call(
        &server,
        ALICE,
        MEM_BOT,
        SecretaryWorkOp::SetIntelligentGrant {
            worker: path(MEM_BOT),
            grant: Some(IntelligentTaskGrant {
                kinds: BTreeSet::from([IntelligentTaskKind::BriefTop]),
                committees: None,
            }),
        },
    )
    .await;
    assert_eq!(self_grant.status(), StatusCode::FORBIDDEN);

    // Human person alice grants MEM_BOT ONLY {MemoryDigest, BriefTop} on `orchard`.
    let granted = work_call(
        &server,
        ALICE,
        "alice",
        SecretaryWorkOp::SetIntelligentGrant {
            worker: path(MEM_BOT),
            grant: Some(IntelligentTaskGrant {
                kinds: BTreeSet::from([
                    IntelligentTaskKind::MemoryDigest,
                    IntelligentTaskKind::BriefTop,
                ]),
                committees: Some(BTreeSet::from([orchard.clone()])),
            }),
        },
    )
    .await;
    assert_eq!(granted.status(), StatusCode::OK);

    // Listing tasks as MEM_BOT shows ONLY `top_orchard` (neither `top_vault` nor `triage_orchard`!).
    let list_resp = work_call(
        &server,
        ALICE,
        MEM_BOT,
        SecretaryWorkOp::ListIntelligentTasks {
            committee: None,
            kind: None,
            include_closed: false,
        },
    )
    .await;
    assert_eq!(list_resp.status(), StatusCode::OK);
    let SecretaryWorkReply::IntelligentTasks { tasks } = list_resp.json().await.unwrap() else {
        panic!("expected IntelligentTasks");
    };
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, top_orchard.id);

    // Explicit attempts to claim `triage_orchard` or `top_vault` fail closed with 403 Forbidden!
    for forbidden_id in [&triage_orchard.id, &top_vault.id] {
        let resp = work_call(
            &server,
            ALICE,
            MEM_BOT,
            SecretaryWorkOp::ClaimIntelligentTask {
                task: forbidden_id.clone(),
                id: EventId::new(),
                lease_secs: Some(60),
            },
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    // MEM_BOT claims `top_orchard`, reports a recoverable execution failure once,
    // re-claims, and then has its grant revoked right before submitting!
    work_call(
        &server,
        ALICE,
        MEM_BOT,
        SecretaryWorkOp::ClaimIntelligentTask {
            task: top_orchard.id.clone(),
            id: EventId::new(),
            lease_secs: Some(60),
        },
    )
    .await
    .error_for_status()
    .unwrap();
    let failed_resp = work_call(
        &server,
        ALICE,
        MEM_BOT,
        SecretaryWorkOp::FailIntelligentTask {
            task: top_orchard.id.clone(),
            id: EventId::new(),
            attempt: 1,
            error: "provider rate limited".into(),
        },
    )
    .await;
    assert_eq!(failed_resp.status(), StatusCode::OK);
    let SecretaryWorkReply::IntelligentTaskSaved {
        task: after_fail, ..
    } = failed_resp.json().await.unwrap()
    else {
        panic!("expected IntelligentTaskSaved");
    };
    assert_eq!(after_fail.state, IntelligentTaskState::Pending);
    assert_eq!(
        after_fail.last_error.as_deref(),
        Some("provider rate limited")
    );

    // Re-claim on attempt 2, then revoke grant before submit -> submit MUST fail with 403 Forbidden!
    work_call(
        &server,
        ALICE,
        MEM_BOT,
        SecretaryWorkOp::ClaimIntelligentTask {
            task: top_orchard.id.clone(),
            id: EventId::new(),
            lease_secs: Some(60),
        },
    )
    .await
    .error_for_status()
    .unwrap();
    work_call(
        &server,
        ALICE,
        "alice",
        SecretaryWorkOp::SetIntelligentGrant {
            worker: path(MEM_BOT),
            grant: None,
        },
    )
    .await
    .error_for_status()
    .unwrap();

    let revoked_submit = work_call(
        &server,
        ALICE,
        MEM_BOT,
        SecretaryWorkOp::SubmitIntelligentTask {
            task: top_orchard.id.clone(),
            id: EventId::new(),
            attempt: 2,
            submission: IntelligentTaskSubmission::BriefTop {
                text: "1. Should be refused after revocation".into(),
            },
        },
    )
    .await;
    assert_eq!(revoked_submit.status(), StatusCode::FORBIDDEN);

    // Restart server on the same SQLite DB: pending/claimed state survives and SEC1 can complete semantic triage.
    server.running.shutdown().await.unwrap();
    let restarted = TestServer::start_configured(store, configure_without_builtin).await;
    let req_root = restarted
        .running
        .admin()
        .expect("test host administration")
        .append(
            NewEvent::new(
                orchard.clone(),
                Kind::Request,
                Address::senator(&path(MEM_BOT)),
                "Run read-only lint check",
            )
            .to(Address::senator(&path(SEC1))),
        )
        .await
        .unwrap();
    // Wait — deterministic triage already triaged `req_root` as own-agent (`RULE_OWN_AGENT`)!
    // Verify SemanticTriage refuses to overwrite an existing deterministic triage!
    let (dup_triage, _) = restarted
        .running
        .admin()
        .expect("test host administration")
        .enqueue_intelligent_task(NewIntelligentTask {
            id: EventId::new(),
            dedup_key: None,
            supersede_prefix: None,
            kind: IntelligentTaskKind::SemanticTriage,
            committee: orchard.clone(),
            thread: Some(req_root.event.seq),
            input_revision: Seq::ZERO,
            from_seq: req_root.event.seq,
            through_seq: req_root.event.seq,
            input_refs: vec![req_root.event.seq],
            payload: serde_json::json!({}),
        })
        .await
        .unwrap();
    work_call(
        &restarted,
        ALICE,
        SEC1,
        SecretaryWorkOp::ClaimIntelligentTask {
            task: dup_triage.id.clone(),
            id: EventId::new(),
            lease_secs: Some(60),
        },
    )
    .await
    .error_for_status()
    .unwrap();
    let overwrite_attempt = work_call(
        &restarted,
        ALICE,
        SEC1,
        SecretaryWorkOp::SubmitIntelligentTask {
            task: dup_triage.id.clone(),
            id: EventId::new(),
            attempt: 1,
            submission: IntelligentTaskSubmission::SemanticTriage {
                verdict: TriageVerdict::Agent,
                reason: "Attempt to overwrite deterministic NeedsHuman triage".into(),
            },
        },
    )
    .await;
    assert_eq!(overwrite_attempt.status(), StatusCode::CONFLICT);

    let thread_events = restarted
        .running
        .admin()
        .expect("test host administration")
        .thread(&orchard, req_root.event.seq)
        .await
        .unwrap();
    let triages: Vec<_> = thread_events.iter().filter_map(TriagePayload::of).collect();
    assert_eq!(triages.len(), 1);
    assert_eq!(triages[0].verdict, TriageVerdict::NeedsHuman);

    // Cross-principal Question root (from bob to alice's SEC1) has no deterministic
    // rule, so SEC1 CAN complete SemanticTriage on it!
    let cross_q = restarted
        .running
        .admin()
        .expect("test host administration")
        .append(
            NewEvent::new(
                orchard.clone(),
                Kind::Question,
                Address::senior(&name("bob")),
                "Can SEC1 summarize the latest canary metrics?",
            )
            .to(Address::senator(&path(SEC1))),
        )
        .await
        .unwrap();
    let (sem_q, _) = restarted
        .running
        .admin()
        .expect("test host administration")
        .enqueue_intelligent_task(NewIntelligentTask {
            id: EventId::new(),
            dedup_key: Some(format!("sem-triage:orchard:{}", cross_q.event.seq)),
            supersede_prefix: None,
            kind: IntelligentTaskKind::SemanticTriage,
            committee: orchard.clone(),
            thread: Some(cross_q.event.seq),
            input_revision: Seq::ZERO,
            from_seq: cross_q.event.seq,
            through_seq: cross_q.event.seq,
            input_refs: vec![cross_q.event.seq],
            payload: serde_json::json!({}),
        })
        .await
        .unwrap();
    work_call(
        &restarted,
        ALICE,
        SEC1,
        SecretaryWorkOp::ClaimIntelligentTask {
            task: sem_q.id.clone(),
            id: EventId::new(),
            lease_secs: Some(60),
        },
    )
    .await
    .error_for_status()
    .unwrap();
    let sem_ok = work_call(
        &restarted,
        ALICE,
        SEC1,
        SecretaryWorkOp::SubmitIntelligentTask {
            task: sem_q.id.clone(),
            id: EventId::new(),
            attempt: 1,
            submission: IntelligentTaskSubmission::SemanticTriage {
                verdict: TriageVerdict::Agent,
                reason: "Read-only metrics question for primary secretary".into(),
            },
        },
    )
    .await;
    assert_eq!(sem_ok.status(), StatusCode::OK);
    let q_events = restarted
        .running
        .admin()
        .expect("test host administration")
        .thread(&orchard, cross_q.event.seq)
        .await
        .unwrap();
    let q_triages: Vec<_> = q_events.iter().filter_map(TriagePayload::of).collect();
    assert_eq!(q_triages.len(), 1);
    assert_eq!(q_triages[0].verdict, TriageVerdict::Agent);

    restarted.running.shutdown().await.unwrap();
}
