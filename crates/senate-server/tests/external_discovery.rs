#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;
#[path = "support/work_call.rs"]
mod work_call;

use common::*;
use reqwest::{Response, StatusCode};
use senate_core::secretary_work::{
    IntelligentTaskGrant, IntelligentTaskItem, IntelligentTaskKind as Task,
    IntelligentTaskSubmission as ResultDraft, SecretaryWorkOp as Op, SecretaryWorkReply as Reply,
};
use senate_core::{
    Address, EventId, Kind, NewEvent, ProposalPayload, Source, TriagePayload, TriageVerdict,
    is_provisional, meta,
};
use senate_log::SqliteStore;
use std::sync::Arc;

async fn start(db: &std::path::Path) -> TestServer {
    start_legacy(db, None).await
}
async fn start_legacy(db: &std::path::Path, kind: Option<Task>) -> TestServer {
    let store = Arc::new(SqliteStore::open(db).await.unwrap());
    if let Some(kind) = kind {
        sins::storage::LogStore::insert_registry(
            store.as_ref(),
            "intelligent-grant:worker",
            serde_json::json!(IntelligentTaskGrant {
                kinds: [kind].into(),
                committees: Some([committee()].into())
            }),
        )
        .await
        .unwrap();
    }
    TestServer::start_configured(store, |config| {
        config.roster.speaker = Some("senator::alice".parse().unwrap());
        config
            .roster
            .secretaries
            .insert(path("alice"), vec![path("desk")]);
        config.roster.agents = ["desk", "worker", "away"]
            .map(|a| seated(a, "alice"))
            .into();
    })
    .await
}

async fn call(server: &TestServer, actor: &str, operation: Op) -> Response {
    work_call::work_call(server, ALICE, actor, operation).await
}

async fn ok(server: &TestServer, actor: &str, op: Op) -> Reply {
    call(server, actor, op)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn list(server: &TestServer, actor: &str, kind: Option<Task>) -> Vec<IntelligentTaskItem> {
    let Reply::IntelligentTasks { tasks } = ok(
        server,
        actor,
        Op::ListIntelligentTasks {
            committee: Some(committee()),
            kind,
            include_closed: false,
        },
    )
    .await
    else {
        panic!()
    };
    tasks
}

async fn claim(server: &TestServer, actor: &str, item: &IntelligentTaskItem) {
    call(
        server,
        actor,
        Op::ClaimIntelligentTask {
            task: item.id.clone(),
            id: EventId::new(),
            lease_secs: None,
        },
    )
    .await
    .error_for_status()
    .unwrap();
}

fn submit(item: &IntelligentTaskItem, submission: ResultDraft) -> Op {
    Op::SubmitIntelligentTask {
        task: item.id.clone(),
        id: EventId::new(),
        attempt: 1,
        submission,
    }
}

fn chat(who: &str, group: &str) -> NewEvent {
    NewEvent::new(committee(), Kind::Chat, person_addr(who), "Friday works").with_source(Source {
        platform: "chat".into(),
        group_id: group.into(),
        group_name: None,
        simulated: false,
        sender_is_bot: false,
        sender_bot_id: None,
        simulated_by: None,
    })
}

fn question(from: &str, to: Address) -> NewEvent {
    NewEvent::new(
        committee(),
        Kind::Question,
        person_addr(from),
        "Who has the report?",
    )
    .to(to)
}

#[tokio::test]
async fn desk_discovers_four_kinds_and_replays_effects_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("desk.db");
    let server = start(&db).await;
    let hub = server.running.admin().expect("test host administration");
    server
        .heartbeat(ALICE, "away")
        .await
        .error_for_status()
        .unwrap();
    let route = hub
        .append(question("bob", Address::Speaker))
        .await
        .unwrap()
        .event
        .seq;
    let q = hub
        .append(question("bob", agent_addr("away")))
        .await
        .unwrap()
        .event
        .seq;
    let own = hub
        .append(question("alice", agent_addr("away")))
        .await
        .unwrap()
        .event
        .seq;
    let mut refs = Vec::new();
    for (who, group) in [("bob", "room"), ("carol", "other"), ("alice", "room")] {
        let chat = chat(who, group);
        let event = hub.append(chat).await.unwrap().event;
        if group == "room" {
            refs.push(event.seq);
        }
    }
    let tasks = list(&server, "desk", None).await;
    assert_eq!(tasks, list(&server, "desk", None).await);
    assert!(
        !tasks
            .iter()
            .any(|item| item.kind == Task::SemanticTriage && item.thread == Some(own))
    );
    let mut receipts = Vec::new();
    for (thread, draft) in [
        (
            Some(route),
            ResultDraft::RouteSelection {
                targets: vec![path("away")],
                reason: "Check the report".into(),
            },
        ),
        (
            None,
            ResultDraft::AgreementCheck {
                summary: Some("Friday".into()),
                refs: refs.clone(),
            },
        ),
        (
            Some(q),
            ResultDraft::SemanticTriage {
                verdict: TriageVerdict::Agent,
                reason: "Read only".into(),
            },
        ),
        (
            Some(own),
            ResultDraft::OfflineCover {
                answer: Some("See the log".into()),
            },
        ),
    ] {
        let item = tasks
            .iter()
            .find(|t| t.kind == draft.kind() && t.thread == thread)
            .unwrap();
        claim(&server, "desk", item).await;
        let invalid = match item.kind {
            Task::RouteSelection => Some(ResultDraft::RouteSelection {
                targets: vec![path("worker")],
                reason: "off committee".into(),
            }),
            Task::AgreementCheck => {
                assert_eq!(item.input_refs, refs);
                Some(ResultDraft::AgreementCheck {
                    summary: Some("Friday".into()),
                    refs: vec![refs[0]],
                })
            }
            _ => None,
        };
        if let Some(bad) = invalid {
            assert!(
                call(&server, "desk", submit(item, bad))
                    .await
                    .status()
                    .is_client_error()
            );
        }
        let op = submit(item, draft);
        let Reply::IntelligentTaskSaved { task, duplicate } = ok(&server, "desk", op.clone()).await
        else {
            panic!()
        };
        assert!(!duplicate);
        receipts.push((op, task.kind, task.result_seq.unwrap()));
    }
    let head = hub.head(&committee()).await.unwrap();
    server.running.shutdown().await.unwrap();
    let server = start(&db).await;
    let hub = server.running.admin().expect("test host administration");
    for (op, kind, seq) in receipts {
        let Reply::IntelligentTaskSaved { duplicate, .. } = ok(&server, "desk", op).await else {
            panic!()
        };
        assert!(duplicate);
        let event = hub.get(&committee(), seq).await.unwrap().unwrap();
        assert_eq!(event.meta[meta::ACTED_BY], "desk");
        match kind {
            Task::RouteSelection => {
                assert_eq!(event.kind, Kind::Question);
                assert_eq!(event.to, [agent_addr("away")]);
                assert_eq!(event.thread, Some(route));
            }
            Task::AgreementCheck => {
                assert!(event.kind == Kind::Note && ProposalPayload::of(&event).is_some())
            }
            Task::SemanticTriage => assert_eq!(
                TriagePayload::of(&event).unwrap().verdict,
                TriageVerdict::Agent
            ),
            Task::OfflineCover => assert!(event.kind == Kind::Answer && is_provisional(&event)),
            _ => panic!(),
        }
    }
    let remaining = list(&server, "desk", None).await;
    assert_eq!(remaining.len(), 1);
    assert_eq!(
        (remaining[0].kind, remaining[0].thread),
        (Task::OfflineCover, Some(q))
    );
    assert_eq!(hub.head(&committee()).await.unwrap(), head);
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn scope_revoke_settlement_and_return_fence_poll_and_submit() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_legacy(&dir.path().join("scope.db"), Some(Task::SemanticTriage)).await;
    let hub = server.running.admin().expect("test host administration");
    let root = hub
        .append(question("bob", agent_addr("away")))
        .await
        .unwrap()
        .event
        .seq;
    hub.append(
        NewEvent::new(committee(), Kind::Request, person_addr("bob"), "Run it")
            .to(agent_addr("away")),
    )
    .await
    .unwrap();
    hub.append(
        NewEvent::new(
            "other".parse().unwrap(),
            Kind::Question,
            person_addr("bob"),
            "Private",
        )
        .to(agent_addr("away")),
    )
    .await
    .unwrap();
    let grant = |enabled: bool| Op::SetIntelligentGrant {
        worker: path("worker"),
        grant: enabled.then(|| IntelligentTaskGrant {
            kinds: [Task::SemanticTriage].into(),
            committees: Some([committee()].into()),
        }),
    };
    let Reply::IntelligentTasks { tasks } = ok(
        &server,
        "worker",
        Op::ListIntelligentTasks {
            committee: None,
            kind: None,
            include_closed: false,
        },
    )
    .await
    else {
        panic!()
    };
    assert_eq!(tasks.len(), 1);
    let task = &tasks[0];
    assert_eq!(
        (&task.committee, task.thread, task.kind),
        (&committee(), Some(root), Task::SemanticTriage)
    );
    claim(&server, "worker", task).await;
    let op = submit(
        task,
        ResultDraft::SemanticTriage {
            verdict: TriageVerdict::Agent,
            reason: "Information only".into(),
        },
    );
    call(&server, "alice", grant(false))
        .await
        .error_for_status()
        .unwrap();
    assert_eq!(
        call(&server, "worker", op.clone()).await.status(),
        StatusCode::FORBIDDEN
    );
    let cover = list(&server, "desk", Some(Task::OfflineCover)).await;
    assert_eq!(cover.len(), 1);
    claim(&server, "desk", &cover[0]).await;
    let stream = server.stream_as(ALICE, Some("away"), None, None).await;
    assert_eq!(
        call(
            &server,
            "desk",
            submit(
                &cover[0],
                ResultDraft::OfflineCover {
                    answer: Some("outdated".into())
                }
            )
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(&server, "alice", grant(true)).await.status(),
        StatusCode::FORBIDDEN
    );
    hub.append(
        NewEvent::new(committee(), Kind::Answer, agent_addr("away"), "Done").in_thread(root),
    )
    .await
    .unwrap();
    assert_eq!(
        call(&server, "worker", op).await.status(),
        StatusCode::FORBIDDEN
    );
    assert!(list(&server, "desk", None).await.is_empty());
    drop(stream);
    server.running.shutdown().await.unwrap();
}

fn cover() -> ResultDraft {
    ResultDraft::OfflineCover {
        answer: Some("See the log".into()),
    }
}

#[tokio::test]
async fn provisional_cover_and_semantic_triage_can_finish_in_either_order() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(&dir.path().join("orders.db")).await;
    let hub = server.running.admin().expect("test host administration");
    let triage = || ResultDraft::SemanticTriage {
        verdict: TriageVerdict::Agent,
        reason: "Information only".into(),
    };
    for drafts in [[cover(), triage()], [triage(), cover()]] {
        let root = hub
            .append(question("bob", agent_addr("away")))
            .await
            .unwrap()
            .event
            .seq;
        let mut refs = vec![root];
        for draft in drafts {
            let tasks = list(&server, "desk", None).await;
            let item = tasks
                .iter()
                .find(|t| t.thread == Some(root) && t.kind == draft.kind())
                .expect("both tasks remain eligible until their own submission");
            assert_eq!(item.input_refs, refs);
            claim(&server, "desk", item).await;
            let Reply::IntelligentTaskSaved { task, .. } =
                ok(&server, "desk", submit(item, draft)).await
            else {
                panic!()
            };
            refs.push(task.result_seq.unwrap());
        }
        let events = hub.thread(&committee(), root).await.unwrap();
        assert_eq!(events.len(), 3);
        assert!(events.iter().any(is_provisional));
        assert!(events.iter().any(|e| TriagePayload::of(e).is_some()));
        assert!(list(&server, "desk", None).await.is_empty());
    }
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn child_cover_settles_docket_and_reaches_reconnecting_desk() {
    use senate_core::{
        ChildSenate,
        api::{EventsPage, events_path},
        derived_event_id,
    };
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("child.db");
    let server = start(&db).await;
    let hub = server.running.admin().expect("test host administration");
    let mut child = ChildSenate::new(name("south"), path("bob"));
    child.last_seen = Some(chrono::Utc::now() - chrono::Duration::minutes(10));
    hub.register_child(child).await.unwrap();
    let desk = Address::child(name("south"), committee());
    let root = hub
        .append(question("alice", desk.clone()))
        .await
        .unwrap()
        .event;
    let tasks = list(&server, "desk", Some(Task::OfflineCover)).await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].payload["child"], "south");
    claim(&server, "desk", &tasks[0]).await;
    ok(&server, "desk", submit(&tasks[0], cover())).await;
    assert!(hub.docket(&committee()).await.unwrap().items.is_empty());
    server.running.shutdown().await.unwrap();

    let server = start(&db).await;
    let hub = server.running.admin().expect("test host administration");
    assert!(hub.docket(&committee()).await.unwrap().items.is_empty());
    // A second claim loses authority when the child returns before submission.
    let pending = hub
        .append(question("alice", desk.clone()))
        .await
        .unwrap()
        .event;
    let tasks = list(&server, "desk", Some(Task::OfflineCover)).await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].thread, Some(pending.seq));
    claim(&server, "desk", &tasks[0]).await;
    hub.set_child_seats(&name("south"), vec![]).await.unwrap();
    assert_eq!(
        call(&server, "desk", submit(&tasks[0], cover()))
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let page: EventsPage = server
        .request(reqwest::Method::GET, &events_path(&committee()), BOB)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let messages: Vec<_> = page
        .events
        .iter()
        .filter(|e| e.to.contains(&desk))
        .collect();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[2].seq, pending.seq);
    assert_eq!(messages[0].seq, root.seq);
    let answer = messages[1];
    assert_eq!(answer.thread, Some(root.seq));
    assert_eq!(
        answer.id,
        derived_event_id(&["child-offline", committee().as_str(), &root.seq.to_string()])
    );
    assert_eq!(answer.kind, Kind::Answer);
    assert_eq!(answer.from, Address::Speaker);
    assert!(!is_provisional(answer));
    assert_eq!(answer.to, [root.from, desk.clone()]);
    assert_eq!(answer.on_behalf_of, Some(desk));
    assert_eq!(answer.meta[meta::CHILD_OFFLINE], "south");
    assert_eq!(answer.meta[meta::ACTED_BY], "desk");
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn recover_effect_before_poll_can_cancel_a_claim_after_failed_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("desk.db");
    let server = start(&db).await;
    server
        .heartbeat(ALICE, "away")
        .await
        .error_for_status()
        .unwrap();
    let hub = server.running.admin().expect("test host administration");
    hub.append(question("bob", agent_addr("away")))
        .await
        .unwrap();
    let kind = Some(Task::SemanticTriage);
    let tasks = list(&server, "desk", kind).await;
    assert_eq!(tasks.len(), 1);
    let task = &tasks[0];
    claim(&server, "desk", task).await;
    let op = submit(
        task,
        ResultDraft::SemanticTriage {
            verdict: TriageVerdict::Agent,
            reason: "Information only".into(),
        },
    );
    let before = hub.head(&committee()).await.unwrap();
    let conn = rusqlite::Connection::open(&db).unwrap();
    // An intent alone cannot complete a task when its log write failed.
    conn.execute_batch(
        "CREATE TRIGGER interrupt_effect BEFORE INSERT ON events
        BEGIN SELECT RAISE(ABORT, 'no effect'); END;",
    )
    .unwrap();
    assert!(
        !call(&server, "desk", op.clone())
            .await
            .status()
            .is_success()
    );
    assert_eq!(hub.head(&committee()).await.unwrap(), before);
    conn.execute_batch("DROP TRIGGER interrupt_effect").unwrap();
    let outstanding = list(&server, "desk", kind).await;
    assert_eq!(outstanding.len(), 1);
    assert_eq!(outstanding[0].id, task.id);
    assert!(outstanding[0].claim.is_some());
    conn.execute_batch("CREATE TRIGGER interrupt_receipt BEFORE UPDATE ON registry
        WHEN NEW.key LIKE 'intelligent-task:%' AND json_extract(NEW.value, '$.item.state') = 'completed'
        BEGIN SELECT RAISE(ABORT, 'lost receipt'); END;").unwrap();
    assert!(
        !call(&server, "desk", op.clone())
            .await
            .status()
            .is_success()
    );
    assert_eq!(hub.head(&committee()).await.unwrap(), before.next());
    conn.execute_batch("DROP TRIGGER interrupt_receipt")
        .unwrap();
    // Denied direct operations cannot reconcile another worker's receipt.
    let pending = task_snapshot(&conn, &task.id);
    assert!(pending["pending_effect"].is_object());
    for denied in [
        Op::ClaimIntelligentTask {
            task: task.id.clone(),
            id: EventId::new(),
            lease_secs: None,
        },
        Op::FailIntelligentTask {
            task: task.id.clone(),
            id: EventId::new(),
            attempt: 1,
            error: "stop".into(),
        },
        op.clone(),
    ] {
        assert_eq!(
            call(&server, "worker", denied).await.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(task_snapshot(&conn, &task.id), pending);
    }
    drop(conn);
    server.running.shutdown().await.unwrap();
    let server = start(&db).await;
    assert!(list(&server, "desk", kind).await.is_empty());
    let Reply::IntelligentTaskSaved {
        task: recovered,
        duplicate,
    } = ok(&server, "desk", op).await
    else {
        panic!()
    };
    assert!(duplicate);
    assert_eq!(recovered.id, task.id);
    assert_eq!(recovered.result_seq, Some(before.next()));
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        before.next()
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn aging_out_an_old_chat_does_not_reoffer_the_same_agreement() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(&dir.path().join("desk.db")).await;
    let hub = server.running.admin().expect("test host administration");
    for who in ["alice", "bob", "alice"] {
        hub.append(chat(who, "room")).await.unwrap();
    }
    for _ in 3..400 {
        hub.append(note("unrelated")).await.unwrap();
    }
    let kind = Some(Task::AgreementCheck);
    let tasks = list(&server, "desk", kind).await;
    assert_eq!(tasks.len(), 1);
    let task = &tasks[0];
    assert_eq!(task.input_refs.len(), 3);
    claim(&server, "desk", task).await;
    let op = submit(
        task,
        ResultDraft::AgreementCheck {
            summary: Some("Friday".into()),
            refs: task.input_refs.clone(),
        },
    );
    let Reply::IntelligentTaskSaved { task, duplicate } = ok(&server, "desk", op).await else {
        panic!()
    };
    assert!(!duplicate);
    let seq = task.result_seq.unwrap();
    assert_eq!(seq.0, 401);
    let event = hub.get(&committee(), seq).await.unwrap().unwrap();
    assert_eq!(event.body, "Friday");
    assert_eq!(event.meta[meta::ACTED_BY], "desk");
    assert!(list(&server, "desk", kind).await.is_empty());
    hub.append(chat("bob", "room")).await.unwrap();
    let fresh = list(&server, "desk", kind).await;
    assert_eq!(fresh.len(), 1);
    assert_ne!(fresh[0].id, task.id);
    server.running.shutdown().await.unwrap();
}

async fn add_activity(server: &TestServer, count: usize) {
    for i in 0..count {
        let from = if i % 2 == 0 { "alice" } else { "bob" };
        server
            .running
            .admin()
            .expect("test host administration")
            .append(NewEvent::new(
                committee(),
                Kind::Answer,
                person_addr(from),
                format!("answer {i}"),
            ))
            .await
            .unwrap();
    }
}

fn task_snapshot(db: &rusqlite::Connection, id: &EventId) -> serde_json::Value {
    let row: String = db
        .query_row(
            "SELECT CAST(value AS TEXT) FROM registry WHERE key = ?",
            [format!("intelligent-task:{id}")],
            |row| row.get(0),
        )
        .unwrap();
    serde_json::from_str(&row).unwrap()
}

async fn check_scoped_poll(granted: Task, filter: Option<Task>) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("desk.db");
    let server = start_legacy(&db, Some(granted)).await;
    let conn = rusqlite::Connection::open(&db).unwrap();
    add_activity(&server, 12).await;
    let digest = Some(Task::MemoryDigest);
    let task = list(&server, "desk", digest).await.remove(0);
    claim(&server, "desk", &task).await;
    let before = task_snapshot(&conn, &task.id);
    assert!(before["item"]["claim"].is_object());
    add_activity(&server, 1).await;
    assert!(list(&server, "worker", filter).await.is_empty());
    assert_eq!(task_snapshot(&conn, &task.id), before);

    // Only an authorized digest scan supersedes the shorter window.
    let next = list(&server, "desk", digest).await;
    assert_eq!(next.len(), 1);
    assert_ne!(next[0].id, task.id);
    assert_eq!(next[0].input_refs.len(), 13);
    let retired = task_snapshot(&conn, &task.id);
    assert_eq!(retired["item"]["state"], "cancelled");
    assert!(retired["item"]["claim"].is_null());
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn unfiltered_route_poll_preserves_digest_lease() {
    check_scoped_poll(Task::RouteSelection, None).await;
}

#[tokio::test]
async fn brief_only_poll_preserves_digest_lease() {
    check_scoped_poll(Task::BriefTop, Some(Task::BriefTop)).await;
}

fn block_new_tasks(conn: &rusqlite::Connection) {
    conn.execute_batch("CREATE TRIGGER block_new BEFORE INSERT ON registry
        WHEN NEW.key LIKE 'intelligent-task:%' AND NOT EXISTS (SELECT 1 FROM registry WHERE key=NEW.key)
        BEGIN SELECT RAISE(ABORT, 'task storage unavailable'); END;").unwrap();
}

#[tokio::test]
async fn discovery_failure_is_not_an_empty_backlog() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("desk.db");
    let server = start(&db).await;
    let conn = rusqlite::Connection::open(&db).unwrap();
    add_activity(&server, 12).await;
    block_new_tasks(&conn);
    let kind = Some(Task::MemoryDigest);
    let response = call(
        &server,
        "desk",
        Op::ListIntelligentTasks {
            committee: Some(committee()),
            kind,
            include_closed: false,
        },
    )
    .await;
    assert!(
        response.status().is_server_error(),
        "{:?}",
        response.status()
    );
    conn.execute_batch("DROP TRIGGER block_new").unwrap();
    assert_eq!(list(&server, "desk", kind).await.len(), 1);
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn committed_digest_recovers_short_tail_after_queue_failure_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("desk.db");
    let server = start(&db).await;
    let conn = rusqlite::Connection::open(&db).unwrap();
    let kind = Some(Task::MemoryDigest);
    add_activity(&server, senate_core::memory::DIGEST_WINDOW + 1).await;
    let last = server
        .running
        .admin()
        .expect("test host administration")
        .head(&committee())
        .await
        .unwrap();
    let task = list(&server, "desk", kind).await.remove(0);
    claim(&server, "desk", &task).await;
    block_new_tasks(&conn);
    let submission = submit(
        &task,
        ResultDraft::MemoryDigest {
            points: vec![],
            memory: vec![],
        },
    );
    let Reply::IntelligentTaskSaved {
        task: saved,
        duplicate,
    } = ok(&server, "desk", submission.clone()).await
    else {
        panic!()
    };
    assert!(!duplicate);
    assert_eq!(saved.result_seq, Some(last.next()));
    conn.execute_batch("DROP TRIGGER block_new").unwrap();
    drop(conn);
    server.running.shutdown().await.unwrap();

    let server = start(&db).await;
    let tail = list(&server, "desk", kind).await;
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].input_refs, [last]);
    assert_eq!(list(&server, "desk", kind).await, tail);
    let Reply::IntelligentTaskSaved {
        task: replay,
        duplicate,
    } = ok(&server, "desk", submission).await
    else {
        panic!()
    };
    assert!(duplicate);
    assert_eq!(saved, replay);
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        last.next()
    );
    claim(&server, "desk", &tail[0]).await;
    add_activity(&server, 1).await;
    let claimed = list(&server, "desk", kind).await;
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].input_refs, [last]);
    assert_eq!(claimed[0].id, tail[0].id);
    assert!(claimed[0].claim.is_some());
    ok(
        &server,
        "desk",
        submit(
            &tail[0],
            ResultDraft::MemoryDigest {
                points: vec![],
                memory: vec![],
            },
        ),
    )
    .await;
    // The fresh answer was not included in the recovered window.
    let fresh = list(&server, "desk", kind).await;
    assert_eq!(fresh.len(), 1);
    assert_eq!(fresh[0].input_refs, [last.next().next()]);
    server.running.shutdown().await.unwrap();
}
