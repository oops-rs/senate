#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;
#[path = "support/work_call.rs"]
mod work_call;

use senate_core::BriefMarkdown as _;
use std::sync::Arc;

use common::*;
use reqwest::StatusCode;
use senate_core::memory::DIGEST_WINDOW;
use senate_core::secretary_work::{
    IntelligentMemoryDraft, IntelligentTaskKind, IntelligentTaskState, IntelligentTaskSubmission,
    SecretaryWorkOp, SecretaryWorkReply,
};
use senate_core::{
    Address, CommitteeId, CommitteeVisibility, DigestPayload, DigestPoint, DigestTrigger, EventId,
    Kind, Locale, MemoryPayload, NewEvent, Seq, meta,
};
use senate_log::SqliteStore;
use senate_server::ServerConfig;
use work_call::work_call;

const SEC1: &str = "codex-sec";
const SEC2: &str = "claude-sec";
const WORKER: &str = "builder-agent";

fn configure_no_builtin(config: &mut ServerConfig) {
    config.roster.speaker = Some("senator::alice".parse().unwrap());
    config
        .roster
        .secretaries
        .insert(path("alice"), vec![path(SEC1), path(SEC2)]);
    config.roster.agents = vec![
        seated(SEC1, "alice"),
        seated(SEC2, "alice"),
        seated(WORKER, "alice"),
    ];
}

async fn complete_empty_digest(server: &TestServer, task: &EventId) {
    work_call(
        server,
        ALICE,
        SEC2,
        SecretaryWorkOp::ClaimIntelligentTask {
            task: task.clone(),
            id: EventId::new(),
            lease_secs: Some(60),
        },
    )
    .await
    .error_for_status()
    .unwrap();
    work_call(
        server,
        ALICE,
        SEC2,
        SecretaryWorkOp::SubmitIntelligentTask {
            task: task.clone(),
            id: EventId::new(),
            attempt: 1,
            submission: IntelligentTaskSubmission::MemoryDigest {
                points: vec![],
                memory: vec![],
            },
        },
    )
    .await
    .error_for_status()
    .unwrap();
}

#[tokio::test]
async fn builtin_disabled_memory_digest_and_brief_top_vertical_slice_with_human_edits_and_restart()
{
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("senate.db");
    let store = Arc::new(SqliteStore::open(&db).await.unwrap());
    let server = TestServer::start_configured(store, configure_no_builtin).await;
    let orchard = CommitteeId::new("orchard").unwrap();

    // Private committee owned by bob: alice's secretary must never see or claim tasks on it.
    let secret = CommitteeId::new("secret-vault").unwrap();
    let make_private = CommitteeVisibility {
        private: true,
        owner: Some(name("bob")),
        members: vec![name("bob")],
        by: name("bob"),
    }
    .event(
        secret.clone(),
        EventId::new(),
        "Make secret-vault private".into(),
    );
    server
        .running
        .admin()
        .expect("test host administration")
        .append(make_private)
        .await
        .unwrap();
    server
        .running
        .admin()
        .expect("test host administration")
        .append(NewEvent::new(
            secret.clone(),
            Kind::Decision,
            Address::senior(&name("bob")),
            "Private vault rotation policy",
        ))
        .await
        .unwrap();

    // 1. Seed substantive committee deliveries (local agent answers, checkpoints, decisions)
    // on `orchard` with Built-in completely disabled.
    let q = server
        .running
        .admin()
        .expect("test host administration")
        .append(
            NewEvent::new(
                orchard.clone(),
                Kind::Question,
                Address::senior(&name("alice")),
                "What did we verify on SQLite WAL recovery?",
            )
            .to(Address::senator(&path(WORKER))),
        )
        .await
        .unwrap();
    let ans = server
        .running
        .admin()
        .expect("test host administration")
        .append(
            NewEvent::new(
                orchard.clone(),
                Kind::Answer,
                Address::senator(&path(WORKER)),
                "Verified WAL recovery across 8 crash states with zero lost commits.",
            )
            .in_thread(q.event.seq)
            .to(Address::senior(&name("alice"))),
        )
        .await
        .unwrap();
    let dec = server
        .running
        .admin()
        .expect("test host administration")
        .append(NewEvent::new(
            orchard.clone(),
            Kind::Decision,
            Address::senior(&name("alice")),
            "Ship SQLite unified log in 0.38.0.",
        ))
        .await
        .unwrap();

    // Base Brief works immediately with ZERO model calls and no BriefTop yet!
    let base_brief = server
        .running
        .admin()
        .expect("test host administration")
        .brief(&orchard)
        .await
        .unwrap();
    assert!(base_brief.top.is_none());
    assert_eq!(base_brief.decisions.len(), 1);
    let base_md = base_brief.to_markdown(Locale::En, 8_000);
    assert!(base_md.contains("Ship SQLite unified log in 0.38.0."));

    // 2. Senate discovers due MemoryDigest + BriefTop tasks independently (zero Built-in!).
    let discovered = server
        .running
        .admin()
        .expect("test host administration")
        .scan_due_memory_tasks(None, DigestTrigger::Quiet)
        .await
        .unwrap();
    assert!(
        discovered
            .iter()
            .any(|t| t.committee == orchard && t.kind == IntelligentTaskKind::MemoryDigest)
    );
    assert!(
        discovered
            .iter()
            .any(|t| t.committee == orchard && t.kind == IntelligentTaskKind::BriefTop)
    );

    // SEC1 lists tasks: sees ONLY `orchard` tasks, NEVER `secret-vault`!
    let listed: SecretaryWorkReply = work_call(
        &server,
        ALICE,
        SEC1,
        SecretaryWorkOp::ListIntelligentTasks {
            committee: None,
            kind: None,
            include_closed: false,
        },
    )
    .await
    .json()
    .await
    .unwrap();
    let SecretaryWorkReply::IntelligentTasks { tasks } = listed else {
        panic!("expected IntelligentTasks");
    };
    assert!(tasks.iter().all(|t| t.committee == orchard));
    let digest_task = tasks
        .iter()
        .find(|t| t.kind == IntelligentTaskKind::MemoryDigest)
        .cloned()
        .unwrap();
    let top_task = tasks
        .iter()
        .find(|t| t.kind == IntelligentTaskKind::BriefTop)
        .cloned()
        .unwrap();
    assert_eq!(digest_task.input_refs, vec![ans.event.seq, dec.event.seq]);

    // Knowing a private task ID must not confer claim authority.
    let private = discovered
        .iter()
        .find(|t| t.committee == secret && t.kind == IntelligentTaskKind::MemoryDigest)
        .unwrap();
    let claim = work_call(
        &server,
        ALICE,
        SEC1,
        SecretaryWorkOp::ClaimIntelligentTask {
            task: private.id.clone(),
            id: EventId::new(),
            lease_secs: None,
        },
    )
    .await;
    assert_eq!(claim.status(), StatusCode::FORBIDDEN);

    // Explicitly querying the private committee fails with 403 Forbidden.
    let secret_attempt = work_call(
        &server,
        ALICE,
        SEC1,
        SecretaryWorkOp::ListIntelligentTasks {
            committee: Some(secret.clone()),
            kind: None,
            include_closed: false,
        },
    )
    .await;
    assert_eq!(secret_attempt.status(), StatusCode::FORBIDDEN);

    // 3. SEC1 claims and submits MemoryDigest + BriefTop.
    for task in [&digest_task, &top_task] {
        work_call(
            &server,
            ALICE,
            SEC1,
            SecretaryWorkOp::ClaimIntelligentTask {
                task: task.id.clone(),
                id: EventId::new(),
                lease_secs: Some(60),
            },
        )
        .await
        .error_for_status()
        .unwrap();
    }

    // A reference outside the selected digest inputs is rejected.
    let unauthorized_ref = work_call(
        &server,
        ALICE,
        SEC1,
        SecretaryWorkOp::SubmitIntelligentTask {
            task: digest_task.id.clone(),
            id: EventId::new(),
            attempt: 1,
            submission: IntelligentTaskSubmission::MemoryDigest {
                points: vec![DigestPoint {
                    text: "Unauthorized ref".into(),
                    refs: vec![Seq(999)],
                }],
                memory: vec![],
            },
        },
    )
    .await;
    assert_eq!(unauthorized_ref.status(), StatusCode::BAD_REQUEST);

    // Valid digest + memory points land cleanly.
    work_call(
        &server,
        ALICE,
        SEC1,
        SecretaryWorkOp::SubmitIntelligentTask {
            task: digest_task.id.clone(),
            id: EventId::new(),
            attempt: 1,
            submission: IntelligentTaskSubmission::MemoryDigest {
                points: vec![DigestPoint {
                    text: "SQLite WAL recovery verified and 0.38.0 log approved".into(),
                    refs: vec![ans.event.seq, dec.event.seq],
                }],
                memory: vec![
                    IntelligentMemoryDraft {
                        text: "SQLite WAL recovery passed 8 crash states".into(),
                        refs: vec![ans.event.seq],
                        supersedes: vec![],
                    },
                    IntelligentMemoryDraft {
                        text: "Legacy Postgres fallback stays enabled".into(),
                        refs: vec![dec.event.seq],
                        supersedes: vec![],
                    },
                ],
            },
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
            task: top_task.id.clone(),
            id: EventId::new(),
            attempt: 1,
            submission: IntelligentTaskSubmission::BriefTop {
                text: "1. Ship SQLite unified log in 0.38.0\n2. Keep crash recovery tests green"
                    .into(),
            },
        },
    )
    .await
    .error_for_status()
    .unwrap();

    // 4. Verify memory_search and Brief read the persisted Digest, MemoryPoints, and BriefTop!
    let hits = server
        .running
        .admin()
        .expect("test host administration")
        .memory_search(&orchard, "WAL crash", 10, false)
        .await
        .unwrap();
    assert_eq!(
        hits.len(),
        3,
        "Fact (score 2) + Digest (WAL) + Focus (crash) are all indexed"
    );
    assert_eq!(hits[0].point.kind, Some(senate_core::PointKind::Fact));
    assert_eq!(
        hits[0].point.text,
        "SQLite WAL recovery passed 8 crash states"
    );
    let brief_after = server
        .running
        .admin()
        .expect("test host administration")
        .brief(&orchard)
        .await
        .unwrap();
    assert_eq!(brief_after.memory.len(), 2);
    let top = brief_after.top.as_ref().unwrap();
    assert_eq!(top.through, Some(dec.event.seq));
    assert!(!top.stale);
    assert!(
        brief_after
            .to_markdown(Locale::En, 8_000)
            .contains(&format!("through seq {}", dec.event.seq))
    );

    // 5. A new decision marks the previous BriefTop `stale = true`, and human correction + deletion
    // blocks late model results and prevents resurrecting deleted facts!
    let pg_hit = server
        .running
        .admin()
        .expect("test host administration")
        .memory_search(&orchard, "Postgres", 10, false)
        .await
        .unwrap();
    let pg_seq = pg_hit[0].point.seq;
    let wal_seq = hits[0].point.seq;

    let dec2 = server
        .running
        .admin()
        .expect("test host administration")
        .append(NewEvent::new(
            orchard.clone(),
            Kind::Decision,
            Address::senior(&name("alice")),
            "Remove Postgres completely in 0.38.0.",
        ))
        .await
        .unwrap();
    let stale_brief = server
        .running
        .admin()
        .expect("test host administration")
        .brief(&orchard)
        .await
        .unwrap();
    assert!(stale_brief.top.as_ref().unwrap().stale);
    assert!(
        stale_brief
            .to_markdown(Locale::En, 8_000)
            .contains("stale — newer decisions recorded")
    );

    // Discover the next window (covering dec2) and have SEC1 claim it BEFORE human edits memory.
    let next_tasks = server
        .running
        .admin()
        .expect("test host administration")
        .scan_due_memory_tasks(Some(&orchard), DigestTrigger::Quiet)
        .await
        .unwrap();
    let stale_digest_task = next_tasks
        .iter()
        .find(|t| t.kind == IntelligentTaskKind::MemoryDigest)
        .cloned()
        .unwrap();
    work_call(
        &server,
        ALICE,
        SEC1,
        SecretaryWorkOp::ClaimIntelligentTask {
            task: stale_digest_task.id.clone(),
            id: EventId::new(),
            lease_secs: Some(60),
        },
    )
    .await
    .error_for_status()
    .unwrap();

    // Human corrects `wal_seq` and deletes `pg_seq`!
    server
        .running
        .admin()
        .expect("test host administration")
        .append(
            NewEvent::new(
                orchard.clone(),
                Kind::Note,
                Address::senior(&name("alice")),
                "SQLite WAL recovery passed 8 crash states on Darwin and Linux",
            )
            .with_meta(
                meta::MEMORY,
                MemoryPayload::Correct {
                    target: wal_seq,
                    refs: vec![ans.event.seq],
                }
                .to_value(),
            ),
        )
        .await
        .unwrap();
    server
        .running
        .admin()
        .expect("test host administration")
        .append(
            NewEvent::new(
                orchard.clone(),
                Kind::Note,
                Address::senior(&name("alice")),
                "",
            )
            .with_meta(
                meta::MEMORY,
                MemoryPayload::Delete {
                    targets: vec![pg_seq],
                }
                .to_value(),
            ),
        )
        .await
        .unwrap();

    // Late submission from SEC1 (snapshot predating human edit!) MUST fail with 409 Conflict!
    let late_submit = work_call(
        &server,
        ALICE,
        SEC1,
        SecretaryWorkOp::SubmitIntelligentTask {
            task: stale_digest_task.id.clone(),
            id: EventId::new(),
            attempt: 1,
            submission: IntelligentTaskSubmission::MemoryDigest {
                points: vec![DigestPoint {
                    text: "Postgres removed".into(),
                    refs: vec![dec2.event.seq],
                }],
                memory: vec![IntelligentMemoryDraft {
                    text: "Try overriding human WAL wording".into(),
                    refs: vec![dec2.event.seq],
                    supersedes: vec![wal_seq],
                }],
            },
        },
    )
    .await;
    assert_eq!(late_submit.status(), StatusCode::CONFLICT);

    // Re-scan creates a fresh revision task; SEC2 completes it with an intentional empty digest
    // (advancing watermark cleanly without duplicating or overriding human edits).
    let refreshed = server
        .running
        .admin()
        .expect("test host administration")
        .scan_due_memory_tasks(Some(&orchard), DigestTrigger::Quiet)
        .await
        .unwrap();
    let fresh_digest = refreshed
        .iter()
        .find(|t| t.kind == IntelligentTaskKind::MemoryDigest)
        .cloned()
        .unwrap();
    complete_empty_digest(&server, &fresh_digest.id).await;

    // 6. Restart server on the same SQLite DB: zero duplicate tasks or digest writes!
    let events_before_restart = server
        .running
        .admin()
        .expect("test host administration")
        .read(&orchard, Seq::ZERO, 100)
        .await
        .unwrap();
    let digest_ids_before = events_before_restart
        .iter()
        .filter(|e| DigestPayload::of(e).is_some())
        .map(|e| &e.id)
        .collect::<Vec<_>>();
    server.running.shutdown().await.unwrap();

    let restarted = TestServer::start_configured(
        Arc::new(SqliteStore::open(&db).await.unwrap()),
        configure_no_builtin,
    )
    .await;
    let post_restart_scan = restarted
        .running
        .admin()
        .expect("test host administration")
        .scan_due_memory_tasks(Some(&orchard), DigestTrigger::Daily)
        .await
        .unwrap();
    assert!(
        post_restart_scan
            .iter()
            .all(|t| t.kind != IntelligentTaskKind::MemoryDigest),
        "no new MemoryDigest task after restart when watermark already covers dec2"
    );
    let events_after_restart = restarted
        .running
        .admin()
        .expect("test host administration")
        .read(&orchard, Seq::ZERO, 100)
        .await
        .unwrap();
    let digest_ids_after = events_after_restart
        .iter()
        .filter(|e| DigestPayload::of(e).is_some())
        .map(|e| &e.id)
        .collect::<Vec<_>>();
    assert_eq!(digest_ids_after, digest_ids_before);
    assert!(
        restarted
            .running
            .admin()
            .expect("test host administration")
            .memory_search(&orchard, "Postgres", 10, false)
            .await
            .unwrap()
            .is_empty(),
        "deleted fact remains deleted after restart"
    );
    let final_wal = restarted
        .running
        .admin()
        .expect("test host administration")
        .memory_search(&orchard, "Darwin", 10, false)
        .await
        .unwrap();
    assert_eq!(final_wal.len(), 1);
    assert!(final_wal[0].point.by_person());
    assert_eq!(
        final_wal[0].point.text,
        "SQLite WAL recovery passed 8 crash states on Darwin and Linux"
    );
    assert_eq!(final_wal[0].point.refs, [ans.event.seq]);

    restarted.running.shutdown().await.unwrap();
}

async fn poll_digest(
    server: &TestServer,
    orchard: &CommitteeId,
) -> senate_core::secretary_work::IntelligentTaskItem {
    let listed: SecretaryWorkReply = work_call(
        server,
        ALICE,
        SEC1,
        SecretaryWorkOp::ListIntelligentTasks {
            committee: Some(orchard.clone()),
            kind: Some(IntelligentTaskKind::MemoryDigest),
            include_closed: false,
        },
    )
    .await
    .json()
    .await
    .unwrap();
    let SecretaryWorkReply::IntelligentTasks { tasks } = listed else {
        panic!("expected IntelligentTasks");
    };
    assert_eq!(tasks.len(), 1);
    tasks.into_iter().next().unwrap()
}

#[tokio::test]
async fn backlog_exceeding_digest_window_batches_oldest_first_without_skipping_early_events() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("senate.db");
    let server = TestServer::start_configured(
        Arc::new(SqliteStore::open(&db).await.unwrap()),
        configure_no_builtin,
    )
    .await;
    let orchard = CommitteeId::new("orchard").unwrap();

    // Append 245 substantive agent deliveries (> DIGEST_WINDOW = 200).
    let mut all_seqs = Vec::with_capacity(245);
    for i in 0..245 {
        let sender = if i % 2 == 0 {
            Address::senator(&path(WORKER))
        } else {
            Address::senator(&path(SEC2))
        };
        let ev = server
            .running
            .admin()
            .expect("test host administration")
            .append(NewEvent::new(
                orchard.clone(),
                Kind::Answer,
                sender,
                format!("Substantive delivery #{i}"),
            ))
            .await
            .unwrap();
        all_seqs.push(ev.event.seq);
    }

    // Public polling alone must discover the first window. A later explicit
    // scan must resolve to exactly the same work.
    let offered = poll_digest(&server, &orchard).await;
    let batch1_tasks = server
        .running
        .admin()
        .expect("test host administration")
        .scan_due_memory_tasks(Some(&orchard), DigestTrigger::Daily)
        .await
        .unwrap();
    let batch1 = batch1_tasks
        .into_iter()
        .find(|t| t.kind == IntelligentTaskKind::MemoryDigest)
        .unwrap();
    assert_eq!(offered, batch1);
    assert_eq!(batch1.input_refs, all_seqs[..DIGEST_WINDOW]);
    assert_eq!(batch1.from_seq, all_seqs[0]);
    assert_eq!(batch1.through_seq, all_seqs[DIGEST_WINDOW - 1]);

    // Pre-commit the digest note + 1st memory point (simulating a crash midway through committing
    // memory points), then submit batch 1 with 2 memory points to prove idempotent partial recovery!
    let key1 = batch1.through_seq.to_string();
    let pre_digest = server
        .running
        .admin()
        .expect("test host administration")
        .append(
            NewEvent::new(
                orchard.clone(),
                Kind::Note,
                Address::Speaker,
                "- Batch 1 summary",
            )
            .with_id(senate_core::derived_event_id(&[
                "digest",
                orchard.as_str(),
                &key1,
            ]))
            .with_meta(
                meta::DIGEST,
                DigestPayload {
                    trigger: DigestTrigger::Quiet,
                    from: batch1.from_seq,
                    through: batch1.through_seq,
                    points: vec![DigestPoint {
                        text: "Batch 1 summary".into(),
                        refs: vec![all_seqs[0]],
                    }],
                }
                .to_value(),
            ),
        )
        .await
        .unwrap();
    server
        .running
        .admin()
        .expect("test host administration")
        .append(
            NewEvent::new(
                orchard.clone(),
                Kind::Note,
                Address::Speaker,
                "First batch memory point",
            )
            .with_id(senate_core::derived_event_id(&[
                "memory",
                orchard.as_str(),
                &key1,
                "0",
            ]))
            .with_meta(
                meta::MEMORY,
                MemoryPayload::Point {
                    refs: vec![all_seqs[0]],
                    supersedes: vec![],
                    digest: Some(pre_digest.event.seq),
                }
                .to_value(),
            ),
        )
        .await
        .unwrap();

    work_call(
        &server,
        ALICE,
        SEC1,
        SecretaryWorkOp::ClaimIntelligentTask {
            task: batch1.id.clone(),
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
            task: batch1.id.clone(),
            id: EventId::new(),
            attempt: 1,
            submission: IntelligentTaskSubmission::MemoryDigest {
                points: vec![DigestPoint {
                    text: "Batch 1 summary".into(),
                    refs: vec![all_seqs[0]],
                }],
                memory: vec![
                    IntelligentMemoryDraft {
                        text: "First batch memory point recovery".into(),
                        refs: vec![all_seqs[0]],
                        supersedes: vec![],
                    },
                    IntelligentMemoryDraft {
                        text: "Second batch memory point added on recovery".into(),
                        refs: vec![all_seqs[DIGEST_WINDOW - 1]],
                        supersedes: vec![],
                    },
                ],
            },
        },
    )
    .await
    .error_for_status()
    .unwrap();

    // Completing batch 1 automatically queued batch 2 for the remaining 45 events (200..245)!
    let batch2 = poll_digest(&server, &orchard).await;
    assert_eq!(batch2.state, IntelligentTaskState::Pending);
    assert_eq!(batch2.input_refs, all_seqs[DIGEST_WINDOW..]);
    assert_eq!(batch2.from_seq, all_seqs[DIGEST_WINDOW]);
    assert_eq!(batch2.through_seq, all_seqs[244]);

    complete_empty_digest(&server, &batch2.id).await;
    assert!(
        server
            .running
            .admin()
            .expect("test host administration")
            .scan_due_memory_tasks(Some(&orchard), DigestTrigger::Daily)
            .await
            .unwrap()
            .is_empty()
    );

    // Verify partial recovery wrote point #1 without duplicating the digest or point #0!
    let brief = server
        .running
        .admin()
        .expect("test host administration")
        .brief(&orchard)
        .await
        .unwrap();
    assert_eq!(brief.memory.len(), 2);
    assert!(
        brief
            .memory
            .iter()
            .any(|p| p.text == "First batch memory point" && p.refs == [all_seqs[0]])
    );
    assert!(
        brief
            .memory
            .iter()
            .any(|p| p.text == "Second batch memory point added on recovery"
                && p.refs == [all_seqs[DIGEST_WINDOW - 1]])
    );

    server.running.shutdown().await.unwrap();
}
