//! Durable ownership and delegation through the same loopback API as a bridge.
#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::path::Path;
use std::sync::Arc;

use common::{ALICE, BOB, TestServer, agent_addr, committee, name, path, seated};
use reqwest::{Method, StatusCode};
use senate_core::{Hub, Kind, NewEvent, Principal, api, roster::PrincipalKind};
use senate_log::{LogStore, MemoryStore, SqliteStore};
use senate_server::TokenConfig;
use serde_json::json;

const SERVICE: &str = "fixture-service";
const HELPER: &str = "claude-helper";

fn robot() -> Principal {
    let mut service = Principal::new(name("robot"));
    service.kind = PrincipalKind::Service;
    service
}

async fn open(db: &Path) -> (TestServer, Arc<SqliteStore>) {
    let store = Arc::new(SqliteStore::open(db).await.unwrap());
    let server = TestServer::start_configured(store.clone(), |c| {
        c.roster.principals.push(robot());
        c.tokens
            .push(TokenConfig::with_token(name("robot"), SERVICE));
        c.roster.speaker = Some(path("robot").into());
    })
    .await;
    (server, store)
}

fn note(agent: &str) -> NewEvent {
    NewEvent::new(committee(), Kind::Note, agent_addr(agent), "fixture")
}

#[tokio::test]
async fn restart_reserves_historical_names_but_allows_first_contact() {
    for fault in ["intact", "missing", "malformed"] {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("seats.db");
        let (first, store) = open(&db).await;
        assert_eq!(
            first.post_event(ALICE, &note(HELPER)).await.status(),
            StatusCode::OK
        );
        assert_eq!(
            first.post_event(SERVICE, &note(HELPER)).await.status(),
            StatusCode::FORBIDDEN
        );
        first.running.shutdown().await.unwrap();
        let key = format!("seat:{HELPER}");
        let record = match fault {
            "intact" => Some(json!({"owner":"alice"})),
            "missing" => None,
            _ => Some(json!({})),
        };
        assert_eq!(
            store.registry_value(&key).await.unwrap(),
            Some(json!({"owner":"alice"}))
        );
        if fault != "intact" {
            store.put_registry(&key, record.clone()).await.unwrap();
        }
        store.close().await.unwrap();

        let (second, store) = open(&db).await;
        let hub = &second.running.hub;
        let roster = hub.roster_now();
        assert!(roster.is_agent(&path(HELPER)));
        assert_eq!(
            roster.owner_of(&path(HELPER)).cloned(),
            (fault == "intact").then(|| name("alice"))
        );
        let before = hub.head(&committee()).await.unwrap();
        assert_eq!(
            second.post_event(SERVICE, &note(HELPER)).await.status(),
            StatusCode::FORBIDDEN,
            "{fault}"
        );
        assert_eq!(
            second.heartbeat(BOB, HELPER).await.status(),
            StatusCode::FORBIDDEN
        );
        let alias = second
            .request(Method::PUT, &format!("/v1/aliases/{HELPER}"), BOB)
            .json(&json!({"committee":committee(),"alias":"other"}))
            .send()
            .await
            .unwrap();
        assert_eq!(alias.status(), StatusCode::FORBIDDEN);
        assert_eq!(hub.head(&committee()).await.unwrap(), before);
        let original = second.post_event(ALICE, &note(HELPER)).await.status();
        assert_eq!(
            original,
            if fault == "intact" {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            }
        );
        assert_eq!(store.registry_value(&key).await.unwrap(), record);

        assert_eq!(
            second.post_event(SERVICE, &note("fresh")).await.status(),
            StatusCode::OK
        );
        assert_eq!(
            store.registry_value("seat:fresh").await.unwrap(),
            Some(json!({"owner":"robot"}))
        );
        second.running.shutdown().await.unwrap();
        store.close().await.unwrap();
    }
}

#[tokio::test]
async fn a_claim_persisted_before_publication_can_only_be_resumed_by_its_owner() {
    let store = Arc::new(MemoryStore::new());
    let server = TestServer::start_with(store.clone(), None).await;
    // Reproduce cancellation after the insert and before the roster update.
    let key = format!("seat:{HELPER}");
    let claim = json!({"owner":"alice"});
    assert!(store.insert_registry(&key, claim.clone()).await.unwrap());
    assert_eq!(server.act_as(BOB, HELPER).await, StatusCode::FORBIDDEN);
    assert!(!server.running.hub.roster_now().knows(&path(HELPER)));
    assert_eq!(store.registry_value(&key).await.unwrap(), Some(claim));
    assert_eq!(server.act_as(ALICE, HELPER).await, StatusCode::OK);
    assert_eq!(
        server.running.hub.roster_now().owner_of(&path(HELPER)),
        Some(&name("alice"))
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_sole_service_cannot_inherit_a_legacy_or_damaged_seat() {
    let store = Arc::new(MemoryStore::new());
    store.append(note("legacy")).await.unwrap();
    store
        .put_registry("seat:broken", Some(json!({})))
        .await
        .unwrap();
    store
        .put_registry("seat:former", Some(json!({"owner":"alice"})))
        .await
        .unwrap();
    let server = TestServer::start_configured(store.clone(), |c| {
        c.roster.principals = vec![robot()];
        c.tokens = vec![TokenConfig::with_token(name("robot"), SERVICE)];
    })
    .await;
    for agent in ["legacy", "broken", "former"] {
        assert_eq!(
            server.post_event(SERVICE, &note(agent)).await.status(),
            StatusCode::FORBIDDEN,
            "{agent}"
        );
        assert_eq!(server.running.hub.roster_now().owner_of(&path(agent)), None);
    }
    server.running.shutdown().await.unwrap();
    // Explicit roster repair restores access without rewriting old events.
    let repaired =
        TestServer::start_configured(store, |c| c.roster.agents.push(seated("legacy", "alice")))
            .await;
    assert_eq!(
        repaired.post_event(ALICE, &note("legacy")).await.status(),
        StatusCode::OK
    );
    repaired.running.shutdown().await.unwrap();
}

async fn office(store: Arc<dyn LogStore>) -> TestServer {
    TestServer::start_configured(store, |c| {
        c.roster.speaker = Some(path("alice").into());
        c.roster.agents.push(seated(HELPER, "alice"));
        c.roster
            .secretaries
            .insert(path("alice"), vec![path(HELPER)]);
    })
    .await
}

fn active(server: &TestServer) -> bool {
    server
        .running
        .hub
        .roster_now()
        .is_active_execution_proxy(&path(HELPER), chrono::Utc::now())
}

#[tokio::test]
async fn generic_registry_cannot_write_or_erase_delegations() {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(
        SqliteStore::open(temp.path().join("office.db"))
            .await
            .unwrap(),
    );
    let server = office(store.clone()).await;
    let hub = &server.running.hub;
    for (key, value) in [
        ("execution-proxies:alice", json!([{"secretary":HELPER}])),
        ("secretaries:alice", json!([HELPER])),
        ("secretary-team:alice", json!([HELPER])),
        ("intelligent-grant:claude-helper", json!({})),
        ("seat:claude-helper", json!({"owner":"bob"})),
        ("append-receipt:fixture", json!("fingerprint")),
    ] {
        assert!(hub.put_registry(key, Some(value)).await.is_err(), "{key}");
        assert!(hub.put_registry(key, None).await.is_err(), "{key}");
        assert_eq!(store.registry_value(key).await.unwrap(), None);
    }
    hub.put_registry("fixture:key", Some(json!(true)))
        .await
        .unwrap();
    assert_eq!(hub.registry("fixture:").await.unwrap().len(), 1);
    store
        .put_registry("append-receipt:fixture", Some(json!("fingerprint")))
        .await
        .unwrap();
    for prefix in ["", "append-", "append-receipt:fixture"] {
        assert!(
            !hub.registry(prefix)
                .await
                .unwrap()
                .iter()
                .any(|(key, _)| key == "append-receipt:fixture")
        );
    }
    assert!(!active(&server));
    server.running.shutdown().await.unwrap();
    let recovered = office(store.clone()).await;
    assert!(!active(&recovered));
    recovered.running.shutdown().await.unwrap();
    store.close().await.unwrap();
}

#[tokio::test]
async fn only_paired_grants_survive_restart_and_legacy_updates_preserve_them() {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(
        SqliteStore::open(temp.path().join("grants.db"))
            .await
            .unwrap(),
    );
    // An orphan grant from an older generic writer cannot borrow the
    // configured desk.
    let grants = json!([{"secretary":HELPER}]);
    store
        .put_registry("execution-proxies:alice", Some(grants.clone()))
        .await
        .unwrap();
    let second = office(store.clone()).await;
    assert!(!active(&second));
    let route = api::secretaries_of_path(&path("alice"));
    for body in [
        json!({"secretaries":[HELPER],"execution_proxies":grants}),
        json!({"secretaries":[HELPER]}),
    ] {
        let response = second
            .request(Method::PUT, &route, ALICE)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(active(&second));
    }
    second.running.shutdown().await.unwrap();
    let third = office(store.clone()).await;
    assert!(active(&third));
    let revoked = third
        .request(Method::PUT, &route, ALICE)
        .json(&json!({"secretaries":[HELPER],"execution_proxies":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), StatusCode::OK);
    third.running.shutdown().await.unwrap();
    let fourth = office(store.clone()).await;
    assert!(!active(&fourth));
    fourth.running.shutdown().await.unwrap();
    store.close().await.unwrap();
}

#[tokio::test]
async fn delegate_recovery_requires_a_live_owner_and_a_human_grantor() {
    let store = Arc::new(MemoryStore::new());
    store
        .put_registry("secretaries:alice", Some(json!([HELPER])))
        .await
        .unwrap();
    store
        .put_registry(
            "execution-proxies:alice",
            Some(json!([{"secretary":HELPER}])),
        )
        .await
        .unwrap();
    let missing = TestServer::start_configured(store.clone(), |c| {
        c.roster.speaker = Some(path("alice").into());
    })
    .await;
    assert!(!active(&missing));
    assert!(missing.running.hub.secretaries().is_empty());
    assert_eq!(missing.act_as(BOB, HELPER).await, StatusCode::FORBIDDEN);
    missing.running.shutdown().await.unwrap();

    let changed = TestServer::start_configured(store, |c| {
        c.roster.speaker = Some(path("alice").into());
        c.roster.principals[0].kind = PrincipalKind::Service;
        c.roster.agents.push(seated(HELPER, "bob"));
    })
    .await;
    assert!(!active(&changed));
    assert!(
        changed
            .running
            .hub
            .roster_now()
            .execution_proxies_of(&path("alice"))
            .is_empty()
    );
    changed.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn principal_refresh_does_not_release_owned_names_or_proxy_rights() {
    let server = TestServer::start_configured(Arc::new(MemoryStore::new()), |c| {
        c.roster.speaker = Some(path("alice").into());
    })
    .await;
    assert_eq!(server.act_as(BOB, HELPER).await, StatusCode::OK);
    let response = server
        .request(
            Method::PUT,
            &api::secretaries_of_path(&path("alice")),
            ALICE,
        )
        .json(&json!({"secretaries":[HELPER],"execution_proxies":[{"secretary":HELPER}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(active(&server));
    server
        .running
        .hub
        .set_principals(vec![Principal::new(name("alice"))])
        .await
        .unwrap();
    assert!(!active(&server));
    assert_eq!(server.act_as(ALICE, HELPER).await, StatusCode::FORBIDDEN);
    // Removing the Speaker must not turn "alice" into the Service's agent.
    assert!(
        server
            .running
            .hub
            .set_principals(vec![robot()])
            .await
            .is_err()
    );
    server.running.shutdown().await.unwrap();
}
