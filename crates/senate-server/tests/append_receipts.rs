//! The authenticated append endpoint may only return the caller's own operation.

#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::Arc;

use common::*;
use reqwest::StatusCode;
use senate_core::api::{AppendResponse, ThreadOperation};
use senate_core::{CommitteeId, EventId, Kind, NewEvent, Refs, Seq};
use senate_log::{LogStore, SqliteStore};
use serde_json::json;

async fn post(server: &TestServer, token: &str, event: &NewEvent) -> AppendResponse {
    server
        .post_event(token, event)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn conflict(server: &TestServer, token: &str, event: &NewEvent) {
    let error = api_error(
        server.post_event(token, event).await,
        StatusCode::CONFLICT,
        "conflict",
    )
    .await;
    assert!(!error.message.contains("original content"));
}

#[tokio::test]
async fn only_the_same_actor_operation_and_payload_can_replay_an_id() {
    let server = TestServer::start().await;
    let event = note("original content");
    let first = post(&server, ALICE, &event).await;
    let mut live = server
        .running
        .admin()
        .expect("test host administration")
        .subscribe();
    let other = |actor: &str| {
        NewEvent::new(committee(), Kind::Note, person_addr(actor), &event.body)
            .with_id(event.id.clone())
    };
    conflict(&server, BOB, &other("bob")).await;
    conflict(&server, ALICE, &other("alice-agent")).await;
    for changed in [
        NewEvent {
            kind: Kind::Question,
            ..event.clone()
        },
        note("changed").with_id(event.id.clone()),
        event.clone().to(person_addr("bob")),
        event.clone().in_thread(first.event.seq),
        event.clone().with_refs(Refs {
            branch: Some("main".into()),
            ..Refs::default()
        }),
        event.clone().with_meta("extension", json!({"revision": 1})),
    ] {
        conflict(&server, ALICE, &changed).await;
    }
    let retry = post(&server, ALICE, &event).await;
    assert!(retry.duplicate);
    assert_eq!(retry.event, first.event);
    assert!(live.try_recv().is_err());
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        first.event.seq
    );

    // Internal producers retain the log's ID-only deduplication.
    let internal = server
        .running
        .admin()
        .expect("test host administration")
        .append(other("bob"))
        .await
        .unwrap();
    assert!(internal.duplicate);
    assert_eq!(internal.event, first.event);
    let elsewhere = NewEvent {
        committee: CommitteeId::new("elsewhere").unwrap(),
        ..other("bob")
    };
    assert!(!post(&server, BOB, &elsewhere).await.duplicate);
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn sqlite_replays_legacy_and_new_receipts_without_rewriting_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("receipts.sqlite");
    let legacy = note("original content").with_meta("extension", json!({"a": 1, "b": 2}));
    let fresh = note("fresh");
    let store = Arc::new(SqliteStore::open(&path).await.unwrap());
    let old = store.append(legacy.clone()).await.unwrap().event;
    let server = TestServer::start_with(store.clone(), None).await;
    let new = post(&server, ALICE, &fresh).await.event;
    let command = ThreadOperation::ReplyTo {
        to: "senator::bob".parse().unwrap(),
        body: "hello".into(),
    }
    .append_command(committee(), person_addr("alice"), new.seq, EventId::new());
    let reply = post(&server, ALICE, &command).await.event;
    server.running.shutdown().await.unwrap();
    store.close().await.unwrap();
    drop(store);

    let store = Arc::new(SqliteStore::open(&path).await.unwrap());
    let server = TestServer::start_with(store.clone(), None).await;
    for (request, stored) in [(&legacy, &old), (&fresh, &new), (&command, &reply)] {
        let retry = post(&server, ALICE, request).await;
        assert!(retry.duplicate);
        assert_eq!(&retry.event, stored);
        conflict(&server, ALICE, &note("other").with_id(request.id.clone())).await;
    }
    // A plain note and a ReplyTo command may materialize the same event.
    let plain = note("hello")
        .in_thread(new.seq)
        .to(person_addr("bob"))
        .with_id(command.id);
    conflict(&server, ALICE, &plain).await;
    assert_eq!(
        store.read(&committee(), Seq::ZERO, 10).await.unwrap(),
        [old, new, reply]
    );
    server.running.shutdown().await.unwrap();
    store.close().await.unwrap();
}

#[tokio::test]
async fn a_conflicting_close_must_not_record_a_decision() {
    let server = TestServer::start().await;
    let root = server.append("root").await;
    let id = EventId::new();
    let close = |decision: Option<&str>| {
        ThreadOperation::Close {
            hold: false,
            reason: None,
            decision: decision.map(str::to_owned),
        }
        .append_command(committee(), person_addr("alice"), root.seq, id.clone())
    };
    let first = post(&server, ALICE, &close(None)).await;
    conflict(&server, ALICE, &close(Some("unrelated decision"))).await;
    let retry = post(&server, ALICE, &close(None)).await;
    assert!(retry.duplicate);
    assert_eq!(retry.event, first.event);
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        first.event.seq
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn execution_decisions_are_scoped_to_the_actor_and_command() {
    let server = TestServer::start().await;
    let root = NewEvent::new(committee(), Kind::Request, person_addr("alice"), "request")
        .to(person_addr("bob"));
    let root = post(&server, ALICE, &root).await.event;
    let id = EventId::new();
    let command = |actor: &str| {
        ThreadOperation::Authorize { refuse: false }.append_command(
            committee(),
            person_addr(actor),
            root.seq,
            id.clone(),
        )
    };
    let first = post(&server, ALICE, &command("alice")).await;
    conflict(&server, BOB, &command("bob")).await;
    conflict(
        &server,
        ALICE,
        &note("different action").with_id(id.clone()),
    )
    .await;
    let retry = post(&server, ALICE, &command("alice")).await;
    assert!(retry.duplicate);
    assert_eq!(retry.event, first.event);
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        first.event.seq
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelled_close_resumes_only_its_original_status_after_restart() {
    use senate_server::{Server, ServerConfig};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cancelled.sqlite");
    let store = Arc::new(SqliteStore::open(&path).await.unwrap());
    let running = Server::builder(ServerConfig::new(roster(), tokens()), store.clone())
        .with_administration(sins::Administration::ServicesAndGovernance)
        .local_person(name("alice"))
        .start()
        .await
        .unwrap();
    let root = running
        .admin()
        .expect("test host administration")
        .append(note("root"))
        .await
        .unwrap()
        .event;
    let mut feed = running
        .admin()
        .expect("test host administration")
        .subscribe();
    let id = EventId::new();
    let close = |hold| {
        ThreadOperation::Close {
            hold,
            reason: Some("done".into()),
            decision: Some("decision".into()),
        }
        .append_command(committee(), person_addr("alice"), root.seq, id.clone())
    };
    let request = reqwest::Client::new()
        .post(format!(
            "{}{}",
            running.base_url(),
            senate_core::api::events_path(&committee())
        ))
        .json(&close(false))
        .build()
        .unwrap();
    // The in-process router is polled here. The writer broadcasts the
    // decision before replying. Drop the request before it can post status.
    let bridge = running.local_bridge.as_ref().unwrap();
    let decision = tokio::select! {
        biased;
        event = feed.recv() => event.unwrap(),
        _ = bridge.send(request, None) => panic!("close finished before decision fan-out"),
    };
    assert_eq!(decision.kind, Kind::Decision);
    running.shutdown().await.unwrap();
    assert_eq!(store.head(&committee()).await.unwrap(), decision.seq);
    store.close().await.unwrap();
    drop(store);

    let store = Arc::new(SqliteStore::open(&path).await.unwrap());
    let server = TestServer::start_with(store.clone(), None).await;
    conflict(&server, ALICE, &close(true)).await;
    conflict(&server, ALICE, &note("unrelated").with_id(id.clone())).await;
    let resumed = post(&server, ALICE, &close(false)).await;
    assert!(!resumed.duplicate);
    assert_eq!(resumed.event.kind, Kind::Status);
    let retry = post(&server, ALICE, &close(false)).await;
    assert!(retry.duplicate);
    assert_eq!(resumed.event, retry.event);
    assert_eq!(
        store.read(&committee(), Seq::ZERO, 10).await.unwrap(),
        [root, decision, resumed.event]
    );
    server.running.shutdown().await.unwrap();
    store.close().await.unwrap();
}

#[tokio::test]
async fn simultaneous_submissions_cannot_both_claim_the_same_operation() {
    let server = TestServer::start().await;
    let root = server.append("root").await;
    let id = EventId::new();
    let actor = person_addr("alice");
    let command = ThreadOperation::ReplyTo {
        to: "senator::bob".parse().unwrap(),
        body: "hello".into(),
    }
    .append_command(committee(), actor, root.seq, id.clone());
    let plain = note("hello")
        .in_thread(root.seq)
        .to(person_addr("bob"))
        .with_id(id);
    let (a, b) = tokio::join!(
        server.post_event(ALICE, &command),
        server.post_event(ALICE, &plain)
    );
    let (winner, loser, original, rejected) = if a.status().is_success() {
        (&command, &plain, a, b)
    } else {
        (&plain, &command, b, a)
    };
    api_error(rejected, StatusCode::CONFLICT, "conflict").await;
    let original = original.json::<AppendResponse>().await.unwrap();
    assert!(!original.duplicate);
    conflict(&server, ALICE, loser).await;
    let retry = post(&server, ALICE, winner).await;
    assert!(retry.duplicate);
    assert_eq!(retry.event, original.event);
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        root.seq.next()
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_writer_rejection_leaves_the_id_free() {
    use senate_core::api::{SetCommitteeArchive, committee_archive_path};
    use senate_log::MemoryStore;
    let store = Arc::new(MemoryStore::new());
    let server = TestServer::start_configured(store.clone(), |config| {
        config.roster.speaker = Some("senator::carol".parse().unwrap());
    })
    .await;
    let root = server.append("root").await;
    let response = server
        .request(
            reqwest::Method::PUT,
            &committee_archive_path(&committee()),
            CAROL,
        )
        .json(&SetCommitteeArchive {
            archived: true,
            id: EventId::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let rejected = note("new root");
    assert_eq!(
        server.post_event(ALICE, &rejected).await.status(),
        StatusCode::BAD_REQUEST
    );
    let reply = note("reply").in_thread(root.seq).with_id(rejected.id);
    assert!(!post(&server, ALICE, &reply).await.duplicate);
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_forward_id_cannot_deliver_a_second_root_in_another_committee() {
    let server = TestServer::start().await;
    let root = server.append("original content").await;
    let targets = ["east", "west"].map(|name| CommitteeId::new(name).unwrap());
    for target in &targets {
        let open = NewEvent::new(target.clone(), Kind::Note, person_addr("alice"), "open");
        post(&server, ALICE, &open).await;
    }
    let id = EventId::new();
    let forward = |target: &CommitteeId| {
        ThreadOperation::Forward {
            to: format!("{target}::senator::bob").parse().unwrap(),
            authorize: false,
            note: None,
        }
        .append_command(committee(), person_addr("alice"), root.seq, id.clone())
    };
    let east = forward(&targets[0]);
    let first = post(&server, ALICE, &east).await;
    conflict(&server, ALICE, &forward(&targets[1])).await;
    conflict(&server, ALICE, &note("unrelated").with_id(id.clone())).await;
    let retry = east.with_meta(
        ThreadOperation::META_KEY,
        json!({"action":"forward","to":"east::senator::bob"}),
    );
    let result = post(&server, ALICE, &retry).await;
    assert!(result.duplicate);
    assert_eq!(result.event, first.event);
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .head(&targets[1])
            .await
            .unwrap(),
        Seq(1)
    );
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        root.seq.next()
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_service_assignment_can_replay_but_never_authorizes_execution() {
    use senate_core::{ExecutionAuthPayload, Principal, PrincipalKind};
    let server = TestServer::start_configured(Arc::new(senate_log::MemoryStore::new()), |config| {
        config.roster.principals[2] = Principal::of_kind(name("carol"), PrincipalKind::Service);
    })
    .await;
    let root = NewEvent::new(committee(), Kind::Request, person_addr("alice"), "review")
        .to(person_addr("carol"));
    let root = post(&server, ALICE, &root).await.event;
    let outsider = server.append("other").await;
    let id = EventId::new();
    let command = |op: ThreadOperation, seq| {
        op.append_command(committee(), person_addr("carol"), seq, id.clone())
    };
    let assign = |name: &str| ThreadOperation::Assign {
        to: format!("senator::{name}").parse().unwrap(),
    };
    let denied = command(assign("bob"), outsider.seq);
    assert_eq!(
        server.post_event(CAROL, &denied).await.status(),
        StatusCode::FORBIDDEN
    );
    let request = command(assign("bob"), root.seq);
    let first = post(&server, CAROL, &request).await;
    assert_eq!(first.event.kind, Kind::Status);
    assert!(ExecutionAuthPayload::of(&first.event).is_none());
    assert!(post(&server, CAROL, &request).await.duplicate);
    conflict(&server, CAROL, &command(assign("alice"), root.seq)).await;
    let grant = command(ThreadOperation::Authorize { refuse: false }, root.seq);
    assert_eq!(
        server.post_event(CAROL, &grant).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        first.event.seq
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_routed_receipt_cannot_be_replayed_as_a_local_append_at_the_destination() {
    use senate_core::meta;
    let server = TestServer::start().await;
    let east = CommitteeId::new("east").unwrap();
    let open = NewEvent::new(east.clone(), Kind::Note, person_addr("alice"), "open");
    post(&server, ALICE, &open).await;
    let routed = note("message").with_meta(meta::INTENDED, json!("east::senator::bob"));
    let first = post(&server, ALICE, &routed).await;
    assert_eq!(first.event.committee, east);
    let local = NewEvent {
        committee: east,
        ..routed.clone()
    };
    conflict(&server, ALICE, &local).await;
    let retry = post(&server, ALICE, &routed).await;
    assert!(retry.duplicate);
    assert_eq!(retry.event, first.event);
    server.running.shutdown().await.unwrap();
}
