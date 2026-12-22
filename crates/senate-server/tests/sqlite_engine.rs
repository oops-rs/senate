//! Independent servers have independent writers and broadcast channels. A
//! database can back just one of them, even through a different store handle.
#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;

use common::{TestServer, WAIT, committee, note, roster, tokens};
use senate_core::Seq;
use senate_log::{LogError, LogStore, SqliteStore};
use senate_server::{Authenticate, Running, Server, ServerConfig, ServerError};
use tokio::net::TcpListener;
use tokio::sync::Notify;

fn config() -> ServerConfig {
    ServerConfig::new(roster(), tokens())
}

fn assert_busy(result: Result<Running, ServerError>) {
    match result {
        Ok(_) => panic!("started a second server on one SQLite log"),
        Err(ServerError::Ownership(LogError::Io(error))) => {
            assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock)
        }
        Err(error) => panic!("expected an ownership conflict, got {error}"),
    }
}

#[tokio::test]
async fn one_engine_across_handles_and_listeners() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("log.db");
    let first = Arc::new(SqliteStore::open(&db).await.unwrap());
    let server = TestServer::start_with(first.clone(), None).await;
    let seed = server.append("seed").await;
    let retained = server
        .running
        .admin()
        .expect("test host administration")
        .clone();
    let other = Arc::new(SqliteStore::open(&db).await.unwrap());
    // If a contender gets as far as alias recovery it will remove this row.
    let aliases = serde_json::json!({});
    other
        .put_registry("senator-aliases", Some(aliases.clone()))
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    assert_busy(
        Server::builder(config(), other.clone())
            .with_administration(sins::Administration::ServicesAndGovernance)
            .start_with_listener(listener)
            .await,
    );
    assert_busy(
        Server::builder(config(), first.clone())
            .with_administration(sins::Administration::ServicesAndGovernance)
            .start()
            .await,
    );
    assert_eq!(
        other.registry_value("senator-aliases").await.unwrap(),
        Some(aliases)
    );
    assert_eq!(other.head(&committee()).await.unwrap(), seed.seq);
    let mut live = retained.subscribe();
    let next = server.append("still serving").await;
    assert_eq!(live.try_recv().unwrap().id, next.id);
    server.running.shutdown().await.unwrap();

    let replacement = Server::builder(config(), other)
        .with_administration(sins::Administration::ServicesAndGovernance)
        .start()
        .await
        .unwrap();
    assert_eq!(
        replacement
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        next.seq
    );
    assert_eq!(first.registry_value("senator-aliases").await.unwrap(), None);
    assert!(
        retained
            .fixture_put_registry("stale", Some(true.into()))
            .await
            .is_err()
    );
    assert_eq!(first.registry_value("stale").await.unwrap(), None);
    replacement.shutdown().await.unwrap();
}

#[tokio::test]
async fn private_databases_do_not_exclude_each_other() {
    let shared = SqliteStore::open(":memory:").await.unwrap();
    let first = Server::builder(config(), Arc::new(shared.clone()))
        .with_administration(sins::Administration::ServicesAndGovernance)
        .start()
        .await
        .unwrap();
    assert_busy(
        Server::builder(config(), Arc::new(shared))
            .with_administration(sins::Administration::ServicesAndGovernance)
            .start()
            .await,
    );
    let independent = Arc::new(SqliteStore::open(":memory:").await.unwrap());
    let second = Server::builder(config(), independent)
        .with_administration(sins::Administration::ServicesAndGovernance)
        .start()
        .await
        .unwrap();
    second.shutdown().await.unwrap();
    first.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_holds_ownership_until_http_drains() {
    #[derive(Default)]
    struct Gate {
        entered: Notify,
        resume: Notify,
    }
    #[async_trait::async_trait]
    impl Authenticate for Gate {
        async fn authenticate(&self, _: &str) -> Option<senate_core::Name> {
            self.entered.notify_one();
            self.resume.notified().await;
            None
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("log");
    let store = Arc::new(SqliteStore::open(&db).await.unwrap());
    let other = Arc::new(SqliteStore::open(&db).await.unwrap());
    let gate = Arc::new(Gate::default());
    let server = Server::builder(config(), store)
        .with_administration(sins::Administration::ServicesAndGovernance)
        .auth(gate.clone())
        .start()
        .await
        .unwrap();
    let pending = tokio::spawn(
        reqwest::Client::new()
            .get(format!("{}/v1/me", server.base_url()))
            .bearer_auth("fixture")
            .send(),
    );
    tokio::time::timeout(WAIT, gate.entered.notified())
        .await
        .unwrap();
    let stopped = server.tree_stopped();
    let shutdown = tokio::spawn(server.shutdown());
    tokio::time::timeout(WAIT, stopped).await.unwrap();
    assert_busy(
        Server::builder(config(), other.clone())
            .with_administration(sins::Administration::ServicesAndGovernance)
            .start()
            .await,
    );
    gate.resume.notify_one();
    pending.await.unwrap().unwrap();
    shutdown.await.unwrap().unwrap();
    Server::builder(config(), other)
        .with_administration(sins::Administration::ServicesAndGovernance)
        .start()
        .await
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}

#[tokio::test]
async fn failed_start_and_drop_allow_a_new_owner() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("log");
    let store = Arc::new(SqliteStore::open(&db).await.unwrap());
    store.append(note("existing committee")).await.unwrap();
    // A legacy alias migration fails after the committee writer has started.
    store
        .put_registry("senator-aliases", Some(true.into()))
        .await
        .unwrap();
    assert!(matches!(
        Server::builder(config(), store.clone())
            .with_administration(sins::Administration::ServicesAndGovernance)
            .start()
            .await,
        Err(ServerError::Aliases(_))
    ));
    store.put_registry("senator-aliases", None).await.unwrap();
    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut conflict = config();
    conflict.listen = occupied.local_addr().unwrap().to_string();
    assert!(matches!(
        Server::builder(conflict, store.clone())
            .with_administration(sins::Administration::ServicesAndGovernance)
            .start()
            .await,
        Err(ServerError::Bind { .. })
    ));
    let owner = Server::builder(config(), store.clone())
        .with_administration(sins::Administration::ServicesAndGovernance)
        .start()
        .await
        .unwrap();
    drop(owner);
    Server::builder(config(), store)
        .with_administration(sins::Administration::ServicesAndGovernance)
        .start()
        .await
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}

#[tokio::test]
async fn one_engine_across_processes() {
    const CHILD: &str = "SENATE_SQLITE_ENGINE_CHILD";
    if std::env::var_os(CHILD).is_some() && std::env::args().any(|a| a == "--exact") {
        // Create our own disposable log. Never open a path from the environment.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("log.db");
        let store = Arc::new(SqliteStore::open(&db).await.unwrap());
        let owner = TestServer::start_with(store.clone(), None).await;
        owner.append("seed").await;
        println!("READY {}", db.display());
        std::io::stdout().flush().unwrap();
        let mut input = String::new();
        std::io::stdin().read_line(&mut input).unwrap();
        owner.running.shutdown().await.unwrap();
        println!("STOPPED");
        std::io::stdout().flush().unwrap();
        // Keep the directory and raw store alive through the handoff.
        std::io::stdin().read_line(&mut input).unwrap();
        store.close().await.unwrap();
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap());
    child.env_clear();
    // Windows sockets do not start in a process without SystemRoot.
    if let Some(root) = std::env::var_os("SystemRoot") {
        child.env("SystemRoot", root);
    }
    let mut child = child
        .args(["--exact", "one_engine_across_processes", "--nocapture"])
        .env("HOME", home.path())
        .env("SENATE_HOME", home.path())
        .env("TMPDIR", home.path())
        .env("TEMP", home.path())
        .env("TMP", home.path())
        .env(CHILD, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let db = lines
        .by_ref()
        .find_map(|line| {
            line.unwrap()
                .split_once("READY ")
                .map(|(_, path)| path.to_owned())
        })
        .unwrap();
    let store = Arc::new(SqliteStore::open(db).await.unwrap());
    let seed = store.read(&committee(), Seq::ZERO, 1).await.unwrap();
    assert_eq!(seed[0].body, "seed");
    let contender = Server::builder(config(), store.clone())
        .with_administration(sins::Administration::ServicesAndGovernance)
        .start()
        .await;
    writeln!(child.stdin.as_mut().unwrap(), "stop").unwrap();
    assert_eq!(lines.next().unwrap().unwrap(), "STOPPED");
    let replacement = TestServer::start_with(store.clone(), None).await;
    let next = replacement.append("handoff").await;
    assert_eq!(next.seq.0, seed[0].seq.0 + 1);
    replacement.running.shutdown().await.unwrap();
    store.close().await.unwrap();
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    assert_busy(contender);
}

// Captured from the SINS 0.2 SQLite writer (Senate 8110fcd5).
#[test]
fn legacy_triage_has_no_structured_grant_or_execution_authority() {
    use senate_core::{ExecutionAuthPayload, TriagePayload, meta};
    let page: senate_core::api::EventsPage = serde_json::from_str(r#"
{"events":[{"seq":1,"committee":"alpha","id":"01MADTAA38Z36GC2ERRZDNBZP3","ts":"2026-12-22T02:47:01.994011Z","kind":"note","from":"senator::alice","body":"legacy","meta":{"triage":{"p_agent":0.0,"p_needs_human":0.0,"p_unsure":0.0,"verdict":"agent"}}}],"has_more":false}
    "#).unwrap();
    let event = &page.events[0];
    let verdict: TriagePayload = serde_json::from_value(event.meta[meta::TRIAGE].clone()).unwrap();
    assert!(verdict.seat_grants.is_none());
    assert_eq!(verdict.value(), event.meta[meta::TRIAGE]);
    assert!(ExecutionAuthPayload::of(event).is_none());
}
