//! An alias may be a word in a script without case (`架构师`), and none
//! may be what a person in the Senate is called.
#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::Arc;

use common::*;
use reqwest::{Method, StatusCode};
use senate_core::alias::CommitteeAliases;
use senate_core::api;
use senate_log::MemoryStore;

const AGENT: &str = "codex-arch";

async fn set_alias(server: &TestServer, alias: &str) -> reqwest::Response {
    server
        .request(Method::PUT, &format!("/v1/aliases/{AGENT}"), ALICE)
        .json(&api::SetAlias {
            alias: path(alias),
            initial: false,
            committee: Some(committee()),
            acted_by: None,
        })
        .send()
        .await
        .unwrap()
}

async fn aliases(server: &TestServer) -> CommitteeAliases {
    server
        .request(Method::GET, "/v1/committee-aliases", ALICE)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_unicode_alias_is_set_resolved_and_removed_over_http() {
    let server = TestServer::start_configured(Arc::new(MemoryStore::new()), |config| {
        config.roster.principals[1].names = vec!["魏德宏".into(), " Bobby ".into()];
    })
    .await;
    assert_eq!(
        server.heartbeat(ALICE, AGENT).await.status(),
        StatusCode::NO_CONTENT
    );

    let response = set_alias(&server, "架构师").await;
    assert_eq!(response.status(), StatusCode::OK);
    let table = aliases(&server).await;
    assert_eq!(table.get(&committee(), &path("架构师")), Some(&path(AGENT)));

    // A person's handle, display name or other name is no alias, ignoring
    // case and surrounding space.
    for taken in ["bob", "魏德宏", "bobby"] {
        let response = set_alias(&server, taken).await;
        assert!(response.status().is_client_error(), "{taken}");
    }
    assert_eq!(
        aliases(&server).await.alias_of(&committee(), &path(AGENT)),
        Some(&path("架构师"))
    );

    // The alias is a URL path segment: the client percent-encodes it and
    // the server decodes it back.
    let response = server
        .request(
            Method::DELETE,
            &format!("/v1/aliases/{AGENT}/架构师"),
            ALICE,
        )
        .query(&api::RemoveAlias {
            committee: Some(committee()),
            acted_by: None,
        })
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
    assert!(aliases(&server).await.is_empty());
}
