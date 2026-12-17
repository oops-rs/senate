//! Revoke a bearer immediately after identification or after write admission.
#![allow(clippy::unwrap_used)]
#[path = "support/common.rs"]
mod common;

use std::sync::{
    Arc,
    atomic::{AtomicIsize, Ordering},
};

use common::{ALICE, BOB, TestServer, committee, name, path};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use senate_core::{Name, Seq, api};
use senate_log::{LogStore, MemoryStore};
use senate_server::{Authenticate, Server, ServerConfig};
use serde_json::json;

const EXPIRING: &str = "expiring-alice";

#[derive(Default)]
struct Directory {
    remaining: AtomicIsize,
}

#[async_trait::async_trait]
impl Authenticate for Directory {
    async fn authenticate(&self, token: &str) -> Option<Name> {
        match token {
            ALICE => Some(name("alice")),
            BOB => Some(name("bob")),
            EXPIRING if self.remaining.fetch_sub(1, Ordering::SeqCst) > 0 => Some(name("alice")),
            _ => None,
        }
    }
}

struct Fixture {
    server: TestServer,
    store: Arc<MemoryStore>,
    auth: Arc<Directory>,
}

impl Fixture {
    async fn start() -> Self {
        let auth = Arc::new(Directory::default());
        let store = Arc::new(MemoryStore::new());
        let mut roster = common::roster();
        roster.agents.push(common::seated("agent", "alice"));
        let running = Server::builder(ServerConfig::new(roster, common::tokens()), store.clone())
            .auth(auth.clone())
            .start()
            .await
            .unwrap();
        Self {
            server: TestServer {
                running,
                client: reqwest::Client::new(),
            },
            store,
            auth,
        }
    }

    async fn send(&self, request: &RequestBuilder, valid_lookups: isize) -> Response {
        self.auth.remaining.store(valid_lookups, Ordering::SeqCst);
        request.try_clone().unwrap().send().await.unwrap()
    }
}

#[tokio::test]
async fn stale_cursor_put_cannot_advance_a_person_or_agent_cursor() {
    let f = Fixture::start().await;
    for owner in ["alice", "agent"] {
        let put = f
            .server
            .request(
                Method::PUT,
                &api::cursor_path(&committee(), "read"),
                EXPIRING,
            )
            .query(&[("senator", owner)])
            .json(&json!({"seq": 7}));
        let cursor = || async {
            f.server
                .running
                .hub
                .owned_cursor(&committee(), &path(owner), "read")
                .await
                .unwrap()
        };
        let denied = f.send(&put, 1).await;
        assert_eq!(cursor().await, Seq::ZERO);
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        assert!(f.send(&put, isize::MAX).await.status().is_success());
        assert_eq!(cursor().await, Seq(7));
    }
    f.server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_first_contact_cannot_register_an_agent() {
    let f = Fixture::start().await;
    let read = f
        .server
        .request(
            Method::GET,
            &api::cursor_path(&committee(), "read"),
            EXPIRING,
        )
        .query(&[("senator", "new-agent")]);
    let denied = f.send(&read, 1).await;
    assert!(!f.server.running.hub.roster_now().knows(&path("new-agent")));
    assert_eq!(
        f.store.registry_value("seat:new-agent").await.unwrap(),
        None
    );
    assert_eq!(f.store.head(&committee()).await.unwrap(), Seq::ZERO);
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    assert_eq!(f.server.act_as(ALICE, "new-agent").await, StatusCode::OK);
    assert_eq!(
        f.server
            .running
            .hub
            .roster_now()
            .owner_of(&path("new-agent")),
        Some(&name("alice"))
    );
    assert_eq!(
        f.store.registry_value("seat:new-agent").await.unwrap(),
        Some(json!({"owner":"alice"}))
    );
    f.server.running.shutdown().await.unwrap();
}
