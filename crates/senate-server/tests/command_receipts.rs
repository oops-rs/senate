//! A committee command can replay only its own, already authenticated action.

#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::Arc;

use common::*;
use reqwest::{Method, Response, StatusCode};
use senate_core::api::{
    self, AppendResponse, CommitteeArchiveInfo, CommitteeVisibilityInfo, ExecutionProxyGrant,
    ExternalBotSeatInfo, ThreadOperation,
};
use senate_core::{Address, EventId, ExternalBotSeatChange, Kind, NewEvent, Seq, meta};
use senate_log::MemoryStore;
use serde_json::{Value, json};

async fn start() -> TestServer {
    TestServer::start_configured(Arc::new(MemoryStore::new()), |config| {
        config.roster.speaker = Some("senator::alice".parse().unwrap());
        config.owners.push(name("bob"));
    })
    .await
}

async fn put(server: &TestServer, token: &str, route: &str, value: Value) -> Response {
    server
        .request(Method::PUT, route, token)
        .json(&value)
        .send()
        .await
        .unwrap()
}

async fn conflict(response: Response) {
    api_error(response, StatusCode::CONFLICT, "conflict").await;
}

#[tokio::test]
async fn an_active_summoned_proxy_can_replay_its_office_signed_grant_until_revoked() {
    const DESK: &str = "claude-desk-summon";
    let server = start().await;
    let hub = server.running.admin().expect("test host administration");
    let office = "office".parse().unwrap();
    let response = server
        .request(Method::POST, &api::heartbeat_path(&office), ALICE)
        .json(&json!({"agent": DESK, "sessions":1, "cursor":0}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let alias = put(
        &server,
        ALICE,
        &format!("/v1/aliases/{DESK}"),
        json!({"alias":"secretary","committee":office}),
    )
    .await;
    assert_eq!(alias.status(), StatusCode::OK);
    let proxy =
        |grants| hub.set_secretaries_with_proxies(path("alice"), vec![path(DESK)], Some(grants));
    proxy(vec![ExecutionProxyGrant {
        secretary: path(DESK),
        expires_at: None,
    }])
    .await
    .unwrap();

    let request = NewEvent::new(committee(), Kind::Request, person_addr("alice"), "review")
        .to(agent_addr(DESK));
    let root = server
        .post_event(ALICE, &request)
        .await
        .json::<AppendResponse>()
        .await
        .unwrap()
        .event;
    let authorize = ThreadOperation::Authorize { refuse: false }.append_command(
        committee(),
        agent_addr(DESK),
        root.seq,
        EventId::new(),
    );
    let first = server
        .post_event(ALICE, &authorize)
        .await
        .json::<AppendResponse>()
        .await
        .unwrap();
    assert_eq!(first.event.from, Address::Speaker);
    assert_eq!(first.event.meta[meta::ACTED_BY], json!(DESK));
    let retry = server.post_event(ALICE, &authorize).await;
    assert_eq!(retry.status(), StatusCode::OK);
    let retry = retry.json::<AppendResponse>().await.unwrap();
    assert!(retry.duplicate);
    assert_eq!(retry.event, first.event);
    proxy(vec![]).await.unwrap();
    assert_eq!(
        server.post_event(ALICE, &authorize).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(hub.head(&committee()).await.unwrap(), first.event.seq);
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_refuses_a_note_id_and_the_opposite_action() {
    let server = start().await;
    let root = server.append("open").await;
    let route = api::committee_archive_path(&committee());
    let archive = |id: &EventId, archived: bool| {
        put(
            &server,
            ALICE,
            &route,
            json!({ "id":id, "archived":archived }),
        )
    };
    conflict(archive(&root.id, true).await).await;
    let id = EventId::new();
    let done = archive(&id, true)
        .await
        .json::<CommitteeArchiveInfo>()
        .await
        .unwrap();
    assert_eq!(done.seq, Some(root.seq.next()));
    conflict(archive(&id, false).await).await;
    assert_eq!(
        archive(&id, true)
            .await
            .json::<CommitteeArchiveInfo>()
            .await
            .unwrap()
            .seq,
        None
    );
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .committees_by_archive()
            .await
            .unwrap()
            .1,
        [committee()]
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_conflicting_visibility_change_keeps_the_current_watchers() {
    let server = start().await;
    let root = server.append("public").await;
    let mut watcher = server.stream(BOB, Some(root.seq.0), None).await;
    let response = put(
        &server,
        ALICE,
        &api::committee_visibility_path(&committee()),
        json!({"id":root.id,"private":true}),
    )
    .await;
    let after = server.append("still public").await;
    assert_eq!(watcher.event().await, Some(after));
    conflict(response).await;
    drop(watcher);
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn already_public_still_checks_the_id_without_appending() {
    let server = start().await;
    let root = server.append("public").await;
    let route = api::committee_visibility_path(&committee());
    conflict(put(&server, BOB, &route, json!({"id":root.id,"private":false})).await).await;
    let noop = put(
        &server,
        BOB,
        &route,
        json!({"id":EventId::new(),"private":false}),
    )
    .await;
    assert_eq!(
        noop.json::<CommitteeVisibilityInfo>().await.unwrap().seq,
        None
    );
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        root.seq
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn visibility_checks_actor_and_normalized_members_even_for_noops() {
    let server = start().await;
    let route = api::committee_visibility_path(&committee());
    let id = EventId::new();
    let private = |token, members: &[&str]| {
        put(
            &server,
            token,
            &route,
            json!({"id":id,"private":true,"members":members}),
        )
    };
    let first = private(BOB, &["carol"])
        .await
        .json::<CommitteeVisibilityInfo>()
        .await
        .unwrap();
    assert_eq!(first.seq, Some(Seq(1)));
    let retry = private(BOB, &["carol", "bob", "carol"])
        .await
        .json::<CommitteeVisibilityInfo>()
        .await
        .unwrap();
    assert_eq!(retry.seq, None);
    conflict(private(ALICE, &["carol"]).await).await;
    conflict(private(BOB, &[]).await).await;
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .committee_visibility(&committee())
            .await
            .unwrap(),
        first
    );
    server.running.shutdown().await.unwrap();
}

fn register(id: &EventId) -> Value {
    json!({"id":id,"change":{"action":"register","platform":"chat","bot_id":"b1",
        "alias":"helper","duty":"lookup","registered_by":"carol","actions":["a","b"]}})
}

#[tokio::test]
async fn bot_registration_refuses_a_note_id_as_a_conflict() {
    let server = start().await;
    let root = server.append("public").await;
    conflict(
        put(
            &server,
            ALICE,
            &api::external_bot_seats_path(&committee()),
            register(&root.id),
        )
        .await,
    )
    .await;
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        root.seq
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn bot_retries_check_actor_action_and_payload_without_reapplying_a_generation() {
    let server = start().await;
    server.append("public").await;
    let route = api::external_bot_seats_path(&committee());
    let bot = |token, value| put(&server, token, &route, value);
    let id = EventId::new();
    let first = bot(ALICE, register(&id))
        .await
        .json::<ExternalBotSeatInfo>()
        .await
        .unwrap();
    let mut equivalent = register(&id);
    equivalent["change"]["generation"] = json!(42);
    equivalent["change"]["platform"] = json!(" CHAT ");
    equivalent["change"]["actions"] = json!(["B", "a", "a"]);
    let replay = bot(ALICE, equivalent)
        .await
        .json::<ExternalBotSeatInfo>()
        .await
        .unwrap();
    assert!(replay.duplicate);
    assert_eq!(first.change, replay.change);
    conflict(bot(BOB, register(&id)).await).await;
    let mut changed = register(&id);
    changed["change"]["duty"] = json!("other");
    conflict(bot(ALICE, changed).await).await;
    let unseat = |key: &EventId| json!({"id":key, "change":{"action":"unseat","platform":"chat","bot_id":"b1","by":"carol"}});
    conflict(bot(ALICE, unseat(&id)).await).await;
    let remove = EventId::new();
    assert_eq!(bot(ALICE, unseat(&remove)).await.status(), StatusCode::OK);
    let retried = bot(ALICE, unseat(&remove))
        .await
        .json::<ExternalBotSeatInfo>()
        .await
        .unwrap();
    assert!(retried.duplicate);
    conflict(bot(BOB, unseat(&remove)).await).await;
    assert!(
        bot(ALICE, register(&id))
            .await
            .json::<ExternalBotSeatInfo>()
            .await
            .unwrap()
            .duplicate
    );
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .external_bot_seats(&committee())
            .await
            .unwrap()
            .seats()
            .count(),
        0
    );
    let next = bot(ALICE, register(&EventId::new()))
        .await
        .json::<ExternalBotSeatInfo>()
        .await
        .unwrap();
    assert!(matches!(next.change,ExternalBotSeatChange::Register(seat) if seat.generation == 2));
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_authorization_command_id_is_occupied_even_when_its_grant_has_a_derived_id() {
    let server = start().await;
    let request = NewEvent::new(committee(), Kind::Request, person_addr("alice"), "review")
        .to(person_addr("bob"));
    let root = server
        .post_event(ALICE, &request)
        .await
        .json::<AppendResponse>()
        .await
        .unwrap()
        .event;
    let command = ThreadOperation::Authorize { refuse: false }.append_command(
        committee(),
        person_addr("alice"),
        root.seq,
        EventId::new(),
    );
    let grant = server
        .post_event(ALICE, &command)
        .await
        .json::<AppendResponse>()
        .await
        .unwrap()
        .event;
    assert_ne!(grant.id, command.id);
    conflict(
        put(
            &server,
            ALICE,
            &api::committee_archive_path(&committee()),
            json!({"archived":true,"id":command.id}),
        )
        .await,
    )
    .await;
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        grant.seq
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn retrying_an_old_public_transition_cannot_reopen_a_private_committee() {
    let server = start().await;
    let route = api::committee_visibility_path(&committee());
    let change = |id: &EventId, private: bool| {
        put(&server, ALICE, &route, json!({"id":id,"private":private}))
    };
    assert_eq!(change(&EventId::new(), true).await.status(), StatusCode::OK);
    let public = EventId::new();
    assert_eq!(change(&public, false).await.status(), StatusCode::OK);
    assert_eq!(change(&EventId::new(), true).await.status(), StatusCode::OK);
    let result = change(&public, false)
        .await
        .json::<CommitteeVisibilityInfo>()
        .await
        .unwrap();
    assert!(result.private);
    assert!(
        server
            .running
            .admin()
            .expect("test host administration")
            .is_committee_private(&committee())
            .await
            .unwrap()
    );
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        Seq(3)
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_occupied_bot_id_is_checked_before_alias_admission_for_new_registrations() {
    let server = start().await;
    server.append("public").await;
    let route = api::external_bot_seats_path(&committee());
    let id = EventId::new();
    assert_eq!(
        put(&server, ALICE, &route, register(&id)).await.status(),
        StatusCode::OK
    );
    let mut changed = register(&id);
    changed["change"]["bot_id"] = json!("different");
    conflict(put(&server, ALICE, &route, changed).await).await;
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn retrying_an_old_policy_returns_the_same_snapshot_as_replay() {
    let store = Arc::new(MemoryStore::new());
    let restart = || TestServer::start_configured(store.clone(), |c| c.owners.push(name("alice")));
    let server = restart().await;
    let route = api::committee_seat_policy_path(&committee());
    let a = json!({"id":EventId::new(),"policy":{"owners":["bob","alice","bob"]}});
    let b = json!({"id":EventId::new(),"policy":{"max_seats_per_owner":2}});
    assert_eq!(
        put(&server, ALICE, &route, a.clone()).await.status(),
        StatusCode::OK
    );
    let current = put(&server, ALICE, &route, b)
        .await
        .json::<api::CommitteeSeatPolicyInfo>()
        .await
        .unwrap();
    let retry = put(&server, ALICE, &route, a)
        .await
        .json::<api::CommitteeSeatPolicyInfo>()
        .await
        .unwrap();
    let running = server
        .running
        .admin()
        .expect("test host administration")
        .committee_seat_policy(&committee())
        .await
        .unwrap();
    server.running.shutdown().await.unwrap();
    let server = restart().await;
    let replayed = server
        .running
        .admin()
        .expect("test host administration")
        .committee_seat_policy(&committee())
        .await
        .unwrap();
    assert_eq!(replayed, current);
    assert_eq!(running, replayed);
    assert_eq!(retry, current);
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn policy_ids_bind_the_author_and_normalized_override() {
    let server = start().await;
    let route = api::committee_seat_policy_path(&committee());
    let id = EventId::new();
    let policy = |actor, owners: &[&str]| {
        put(
            &server,
            actor,
            &route,
            json!({"id":id,"policy":{"owners":owners}}),
        )
    };
    assert_eq!(
        policy(ALICE, &["bob", "alice"]).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        policy(ALICE, &["alice", "bob", "bob"]).await.status(),
        StatusCode::OK
    );
    conflict(policy(ALICE, &["alice"]).await).await;
    conflict(policy(BOB, &["alice", "bob"]).await).await;
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_old_join_cannot_replace_the_next_seat_or_release_a_kept_alias() {
    let server = TestServer::start_configured(Arc::new(MemoryStore::new()), |c| {
        c.roster.agents = vec![seated("claude-old", "alice"), seated("claude-new", "alice")];
        c.seat_duty_policy = senate_core::SeatDutyPolicy::Require;
    })
    .await;
    let route = api::committee_seat_path(&committee());
    let seat = |body| put(&server, ALICE, &route, body);
    let join = |agent| json!({"id":EventId::new(),"action":"join","senator":agent,"duty":"commons / 飞书审批"});
    let old = join("claude-old");
    assert_eq!(seat(old.clone()).await.status(), StatusCode::OK);
    let alias = put(
        &server,
        ALICE,
        "/v1/aliases/claude-old",
        json!({"committee":committee(),"alias":"approver"}),
    )
    .await;
    assert_eq!(alias.status(), StatusCode::OK);
    let leave =
        json!({"id":EventId::new(),"action":"unseat","senator":"claude-old","keep_alias":true});
    let removed = seat(leave.clone())
        .await
        .json::<api::CommitteeSeatInfo>()
        .await
        .unwrap();
    assert_eq!(seat(join("claude-new")).await.status(), StatusCode::OK);
    let hub = server.running.admin().expect("test host administration");
    let head = hub.head(&committee()).await.unwrap();
    let replay = seat(old.clone())
        .await
        .json::<api::CommitteeSeatInfo>()
        .await
        .unwrap();
    assert!(replay.duplicate);
    assert_eq!(replay.seq, removed.seq);
    assert_eq!(replay.action, removed.action);
    assert_eq!(hub.head(&committee()).await.unwrap(), head);
    let mut changed = old;
    changed["duty"] = json!("review release notes");
    conflict(seat(changed).await).await;
    let mut changed = leave;
    changed["keep_alias"] = json!(false);
    conflict(seat(changed).await).await;
    assert_eq!(
        hub.aliases()
            .await
            .unwrap()
            .alias_of(&committee(), &path("claude-old")),
        Some(&path("approver"))
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_join_with_an_occupied_id_cannot_write_a_duty() {
    let server = TestServer::start_configured(Arc::new(MemoryStore::new()), |c| {
        c.roster.agents = vec![seated("claude", "alice")];
        c.seat_duty_policy = senate_core::SeatDutyPolicy::Require;
    })
    .await;
    let note = server.append("open").await;
    let response = put(
        &server,
        ALICE,
        &api::committee_seat_path(&committee()),
        json!({"id":note.id,"action":"join","senator":"claude","duty":"commons / 飞书审批"}),
    )
    .await;
    assert_eq!(
        server
            .running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        note.seq
    );
    conflict(response).await;
    server.running.shutdown().await.unwrap();
}
