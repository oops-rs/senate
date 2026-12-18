//! Real HTTP intake, reserved provenance and durable schedule receipts.
#![allow(clippy::unwrap_used)]
#[path = "support/common.rs"]
mod common;
use common::*;
use reqwest::{Method, StatusCode};
use senate_core::{
    Address, Kind, NewEvent, Seq,
    trigger::{self, Admin},
};
use senate_log::{LogStore, MemoryStore, SqliteStore};
use senate_server::ServerConfig;
use serde_json::{Value, json};
use std::sync::Arc;

fn config(text: &str) -> trigger::Config {
    toml::from_str(text).unwrap()
}
const SCHEDULE: &str = r#"
[[schedules]]
name = "nightly"
committee = "refund-v2"
cron = "* * * * *"
prompt = "Check dependencies"
"#;

#[test]
fn load_validates_config_and_preserves_unrelated_sections() {
    let base = "listen='127.0.0.1:0'\ndatabase_url='memory:'\n";
    let good = format!("{base}{SCHEDULE}\n[model]\nid='model-name'");
    let cfg = ServerConfig::from_toml_str(&good).unwrap();
    assert_eq!(cfg.triggers.schedules.len(), 1);
    assert!(cfg.extra.contains_key("model"));
    assert!(!cfg.extra.contains_key("schedules"));
    for bad in [
        SCHEDULE.replace("* * * * *", "* * * *"),
        SCHEDULE.replace("nightly", "x/y"),
        format!("{SCHEDULE}{SCHEDULE}"),
        format!("{SCHEDULE}to='committee'"),
        format!("{SCHEDULE}kind='decision'"),
        format!("{SCHEDULE}enabld=false"),
    ] {
        assert!(
            ServerConfig::from_toml_str(&format!("{base}{bad}")).is_err(),
            "{bad}"
        );
    }
}

#[tokio::test]
async fn signed_http_intake_and_private_manual_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let keyfile = dir.path().join("key");
    std::fs::write(&keyfile, "test-hook-key\n").unwrap();
    let text = format!(
        r#"
[[webhooks]]
name = "build"
committee = "refund-v2"
template = "{{{{event}}}} {{{{title}}}}"
secret_file = {:?}
events = ["workflow_run"]
"#,
        keyfile
    );
    let server =
        TestServer::start_configured(Arc::new(MemoryStore::new()), |c| c.triggers = config(&text))
            .await;
    let endpoint = server.url("/v1/webhooks/build");
    let body = r#"{"title":"Build report"}"#;
    let signature = format!(
        "sha256={}",
        hex::encode(
            ring::hmac::sign(
                &ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b"test-hook-key"),
                body.as_bytes()
            )
            .as_ref()
        )
    );
    let post = || {
        server
            .client
            .post(&endpoint)
            .body(body)
            .header("X-GitHub-Event", "workflow_run")
            .header("X-GitHub-Delivery", "first")
    };
    assert_eq!(
        post().send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post()
            .header("X-Hub-Signature-256", "sha256=bad")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post()
            .header("X-Hub-Signature-256", &signature)
            .body("changed")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    for (header, result) in [
        ("X-Hub-Signature-256", "posted"),
        ("X-Senate-Signature-256", "duplicate"),
    ] {
        let response = post().header(header, &signature).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().await.unwrap()["outcome"], result);
    }
    assert_eq!(
        server
            .client
            .post(&endpoint)
            .header("X-Gitlab-Token", "test-hook-key")
            .header("X-Gitlab-Event", "unlisted")
            .body(body)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["outcome"],
        "filtered"
    );
    assert_eq!(
        server
            .client
            .post(&endpoint)
            .body(vec![0; trigger::BODY_LIMIT + 1])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    for command in [
        Admin::Run {
            name: "nightly".into(),
        },
        Admin::Send {
            name: "build".into(),
            payload: json!({}),
        },
    ] {
        assert_eq!(
            server
                .request(Method::POST, trigger::ADMIN_PATH, ALICE)
                .json(&command)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    let replay = server
        .client
        .post(&endpoint)
        .body(body)
        .header("X-Senate-Event", "workflow_run")
        .header("X-Senate-Delivery", "second")
        .header("X-Senate-Signature-256", &signature)
        .send()
        .await
        .unwrap();
    assert_eq!(
        replay.json::<Value>().await.unwrap()["outcome"],
        "duplicate"
    );
    let rows: Vec<trigger::Row> = server
        .request(Method::POST, trigger::ADMIN_PATH, ALICE)
        .json(&Admin::List)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(rows[0].outcome.as_deref(), Some("duplicate"));
    let forged = NewEvent::new(committee(), Kind::Note, person_addr("alice"), "x")
        .with_meta("trigger", json!({"type":"webhook"}));
    assert_eq!(
        server.post_event(ALICE, &forged).await.status(),
        StatusCode::FORBIDDEN
    );
    let events = server
        .running
        .admin()
        .expect("test host administration")
        .read(&committee(), Seq::ZERO, 20)
        .await
        .unwrap();
    assert_eq!(events.len(), 2, "{events:#?}");
    assert_eq!(events[0].from.to_string(), "trigger::build");
    assert_eq!(events[0].to, vec![Address::Chair]);
    assert_eq!(events[0].meta["trigger"]["delivery_id"], "first");
    assert_eq!(events[0].body, "workflow_run Build report");
    assert_eq!(events[1].from, Address::Speaker);
    assert_eq!(events[1].thread, Some(events[0].seq));
    assert!(senate_core::TriagePayload::of(&events[1]).is_some());
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_persisted_due_minute_survives_append_before_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log.db");
    let first = SqliteStore::open(&path).await.unwrap();
    // Seed a due slot for an infrequent schedule. Its next natural
    // occurrence cannot land in the middle of this restart assertion.
    let schedule = SCHEDULE.replace("* * * * *", "0 0 29 2 *");
    let key = "trigger:schedule:nightly";
    first
        .put_registry(
            key,
            Some(json!({
                "calendar":"0 0 29 2 * UTC refund-v2", "next":"2024-02-29T00:00:00Z"
            })),
        )
        .await
        .unwrap();
    let server =
        TestServer::start_configured(Arc::new(first), |c| c.triggers = config(&schedule)).await;
    let rows: Vec<trigger::Row> = server
        .request(Method::POST, trigger::ADMIN_PATH, ALICE)
        .json(&Admin::List)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = &rows[0];
    assert_eq!(row.outcome.as_deref(), Some("posted"));
    let first = server
        .running
        .admin()
        .expect("test host administration")
        .read(&committee(), Seq::ZERO, 10)
        .await
        .unwrap()
        .remove(0);
    server.running.shutdown().await.unwrap();
    let store = Arc::new(SqliteStore::open(path).await.unwrap());
    // Restore the persisted cursor to the time just before its post was
    // acknowledged. The writer already committed the event for this slot.
    let mut status = store.registry_value(key).await.unwrap().unwrap();
    status["next"] = first.meta["trigger"]["delivery_id"].clone();
    status["outcome"] = Value::Null;
    store.put_registry(key, Some(status)).await.unwrap();
    let server =
        TestServer::start_configured(store.clone(), |c| c.triggers = config(&schedule)).await;
    assert_eq!(
        store.registry_value(key).await.unwrap().unwrap()["outcome"],
        "posted"
    );
    let events = server
        .running
        .admin()
        .expect("test host administration")
        .read(&committee(), Seq::ZERO, 10)
        .await
        .unwrap();
    assert_eq!(events.len(), 2, "{events:#?}");
    assert_eq!(events[0].id, first.id);
    assert_eq!(events[1].from, Address::Speaker);
    assert_eq!(events[1].thread, Some(events[0].seq));
    assert!(senate_core::TriagePayload::of(&events[1]).is_some());
    server.running.shutdown().await.unwrap();
}
