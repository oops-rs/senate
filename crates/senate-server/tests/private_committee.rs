//! Private committee ACL, anti-enumeration, caller-committee agent isolation,
//! bidirectional cross-committee blocking, live stream eviction, and Speaker
//! administration boundaries.

#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use reqwest::{Method, Response, StatusCode};
use senate_core::api::{
    self, CommitteeVisibilityInfo, DirectoryReply, Me, Resolved, SetCommitteeVisibility,
};
use senate_core::{Address, CommitteeId, EventId, Kind, Name, NewEvent, meta};
use senate_log::MemoryStore;

fn stealth() -> CommitteeId {
    CommitteeId::new("stealth").unwrap()
}

fn public_comm() -> CommitteeId {
    CommitteeId::new("public-comm").unwrap()
}

async fn put_visibility(
    server: &TestServer,
    committee: &CommitteeId,
    token: &str,
    private: bool,
    members: Option<Vec<&str>>,
    caller_committee: Option<&str>,
) -> Response {
    let mut req = server
        .request(
            Method::PUT,
            &api::committee_visibility_path(committee),
            token,
        )
        .json(&SetCommitteeVisibility {
            private,
            members: members.map(|m| m.into_iter().map(|n| Name::new(n).unwrap()).collect()),
            id: EventId::new(),
        });
    if let Some(caller) = caller_committee {
        req = req.header(api::CALLER_COMMITTEE_HEADER, caller);
    }
    req.send().await.unwrap()
}

async fn get_me(server: &TestServer, token: &str, caller: Option<&str>) -> Me {
    let mut req = server.request(Method::GET, "/v1/me", token);
    if let Some(c) = caller {
        req = req.header(api::CALLER_COMMITTEE_HEADER, c);
    }
    req.send().await.unwrap().json().await.unwrap()
}

async fn get_directory(server: &TestServer, token: &str, caller: Option<&str>) -> DirectoryReply {
    let mut req = server.request(Method::GET, api::DIRECTORY_PATH, token);
    if let Some(c) = caller {
        req = req.header(api::CALLER_COMMITTEE_HEADER, c);
    }
    req.send().await.unwrap().json().await.unwrap()
}

#[tokio::test]
async fn private_committee_acl_anti_enumeration_and_agent_isolation() {
    let server = TestServer::start_configured(Arc::new(MemoryStore::new()), |config| {
        config.roster.speaker = Some("senator::carol".parse().unwrap());
    })
    .await;

    // Seed a public committee first.
    let open_pub = NewEvent::new(
        public_comm(),
        Kind::Note,
        Address::senator(&path("alice")),
        "public hello",
    );
    assert_eq!(
        server
            .request(Method::POST, &api::events_path(&public_comm()), ALICE)
            .json(&open_pub)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // 1. Any person (Alice, non-Speaker) can open a brand-new Private committee.
    let created = put_visibility(&server, &stealth(), ALICE, true, None, None).await;
    assert_eq!(created.status(), StatusCode::OK);
    let info: CommitteeVisibilityInfo = created.json().await.unwrap();
    assert!(info.private);
    assert_eq!(info.owner.as_ref().map(|n| n.as_str()), Some("alice"));
    assert_eq!(info.members, vec![Name::new("alice").unwrap()]);

    // Alice (person, no caller-committee header) sees stealth in /v1/me and /v1/directory.
    let alice_me = get_me(&server, ALICE, None).await;
    assert!(alice_me.committees.contains(&stealth()));
    assert!(alice_me.private.iter().any(|v| v.committee == stealth()));
    let alice_dir = get_directory(&server, ALICE, None).await;
    assert!(alice_dir.committees.iter().any(|c| c.id == stealth()));

    // 2. Bob (non-member) cannot see stealth anywhere and gets 404 (anti-enumeration).
    let bob_me = get_me(&server, BOB, None).await;
    assert!(!bob_me.committees.contains(&stealth()));
    assert!(bob_me.private.is_empty());
    let bob_dir = get_directory(&server, BOB, None).await;
    assert!(!bob_dir.committees.iter().any(|c| c.id == stealth()));

    for path_str in [
        api::events_path(&stealth()),
        api::brief_path(&stealth()),
        api::threads_path(&stealth()),
        api::committee_visibility_path(&stealth()),
    ] {
        let resp = server
            .request(Method::GET, &path_str, BOB)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "path {path_str}");
    }
    let resolved: Resolved = server
        .request(Method::GET, "/v1/resolve?name=stealth::chair", BOB)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // The answer for a committee that does not exist.
    assert!(matches!(resolved, Resolved::Elsewhere));

    // 3. Carol (Speaker, not in members) does NOT see Alice's private committee in
    //    her normal /v1/me or /v1/directory, but CAN explicitly inspect /visibility.
    let carol_me = get_me(&server, CAROL, None).await;
    assert!(!carol_me.committees.contains(&stealth()));
    let carol_vis = server
        .request(
            Method::GET,
            &api::committee_visibility_path(&stealth()),
            CAROL,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(carol_vis.status(), StatusCode::OK);

    // 4. Same-owner outside-committee agent isolation: Alice's agent seated in
    //    `public-comm` (or `office` default Secretary) CANNOT see `stealth`.
    for caller in ["public-comm", "office"] {
        let me = get_me(&server, ALICE, Some(caller)).await;
        assert!(
            !me.committees.contains(&stealth()),
            "caller {caller} must not see stealth in /v1/me"
        );
        let dir = get_directory(&server, ALICE, Some(caller)).await;
        assert!(
            !dir.committees.iter().any(|c| c.id == stealth()),
            "caller {caller} must not see stealth in /v1/directory"
        );
        let read = server
            .request(Method::GET, &api::events_path(&stealth()), ALICE)
            .header(api::CALLER_COMMITTEE_HEADER, caller)
            .send()
            .await
            .unwrap();
        assert_eq!(read.status(), StatusCode::NOT_FOUND);
    }

    // Agent seated inside `stealth` CAN read `stealth` and sees ONLY `stealth` in directory.
    let inside_dir = get_directory(&server, ALICE, Some("stealth")).await;
    assert_eq!(inside_dir.committees.len(), 1);
    assert_eq!(inside_dir.committees[0].id, stealth());

    // Agents can NEVER mutate visibility.
    let agent_flip = put_visibility(&server, &stealth(), ALICE, false, None, Some("stealth")).await;
    assert_eq!(agent_flip.status(), StatusCode::FORBIDDEN);

    // Forged meta.committee_visibility on /events is refused.
    let forged = NewEvent::new(
        stealth(),
        Kind::Note,
        Address::senator(&path("alice")),
        "forged",
    )
    .with_meta(
        meta::COMMITTEE_VISIBILITY,
        serde_json::json!({"private": false, "by": "alice"}),
    );
    let forged_resp = server
        .request(Method::POST, &api::events_path(&stealth()), ALICE)
        .json(&forged)
        .send()
        .await
        .unwrap();
    assert_eq!(forged_resp.status(), StatusCode::FORBIDDEN);

    // 5. Privatizing an existing PUBLIC committee requires Speaker in person.
    let alice_priv_pub = put_visibility(&server, &public_comm(), ALICE, true, None, None).await;
    assert_eq!(alice_priv_pub.status(), StatusCode::FORBIDDEN);

    // 6. Bidirectional cross-committee blocking:
    //    - Outbound from stealth to public-comm -> 403
    //    - Inbound from public-comm to stealth -> 404
    let outbound = NewEvent::new(
        stealth(),
        Kind::Question,
        Address::senator(&path("alice")),
        "leaking out",
    )
    .with_meta(
        meta::INTENDED,
        serde_json::json!("public-comm::senator::alice"),
    );
    let out_resp = server
        .request(Method::POST, &api::events_path(&stealth()), ALICE)
        .json(&outbound)
        .send()
        .await
        .unwrap();
    assert_eq!(out_resp.status(), StatusCode::FORBIDDEN);

    let inbound = NewEvent::new(
        public_comm(),
        Kind::Question,
        Address::senator(&path("alice")),
        "reaching in",
    )
    .with_meta(meta::INTENDED, serde_json::json!("stealth::senator::alice"));
    let in_resp = server
        .request(Method::POST, &api::events_path(&public_comm()), ALICE)
        .json(&inbound)
        .send()
        .await
        .unwrap();
    assert_eq!(in_resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn privatizing_public_committee_evicts_non_member_streams_and_preserves_chair() {
    let server = TestServer::start_configured(Arc::new(MemoryStore::new()), |config| {
        config.roster.speaker = Some("senator::carol".parse().unwrap());
    })
    .await;

    // Seat Alice's agent as chair on `public-comm`.
    let agent = path("claude-chair");
    let first = NewEvent::new(
        public_comm(),
        Kind::Note,
        Address::senator(&agent),
        "chair online",
    );
    assert_eq!(
        server
            .request(Method::POST, &api::events_path(&public_comm()), ALICE)
            .json(&first)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let chair_before = server
        .running
        .admin()
        .expect("test host administration")
        .chair(&public_comm())
        .await
        .unwrap();
    assert_eq!(chair_before.chair, Some(agent.clone()));

    // Bob opens a live watcher SSE stream on `public-comm`.
    let mut bob_stream = server
        .request(Method::GET, &api::stream_path(&public_comm()), BOB)
        .query(&[("after", "0")])
        .send()
        .await
        .unwrap();
    assert_eq!(bob_stream.status(), StatusCode::OK);
    // Read initial chunk so the stream is live.
    let initial = tokio::time::timeout(Duration::from_secs(3), bob_stream.chunk())
        .await
        .unwrap()
        .unwrap();
    assert!(initial.is_some());

    // Speaker (Carol) privatizes `public-comm` with members = [carol, alice] (excluding Bob).
    let priv_resp = put_visibility(
        &server,
        &public_comm(),
        CAROL,
        true,
        Some(vec!["carol", "alice"]),
        None,
    )
    .await;
    assert_eq!(priv_resp.status(), StatusCode::OK);

    // Post a secret message after privatization.
    let secret = NewEvent::new(
        public_comm(),
        Kind::Note,
        Address::senator(&path("carol")),
        "TOP-SECRET-IDEA",
    );
    assert_eq!(
        server
            .request(Method::POST, &api::events_path(&public_comm()), CAROL)
            .json(&secret)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Bob's stream must terminate cleanly without receiving TOP-SECRET-IDEA.
    let mut drained = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(500), bob_stream.chunk()).await {
            Ok(Ok(Some(bytes))) => {
                drained.push_str(&String::from_utf8_lossy(&bytes));
            }
            Ok(Ok(None)) => break,
            Ok(Err(_)) => break,
            Err(_) => break,
        }
    }
    assert!(
        !drained.contains("TOP-SECRET-IDEA"),
        "evicted stream must never receive private events: {drained}"
    );
    assert!(
        !drained.contains("committee_visibility"),
        "evicted stream must never receive visibility event: {drained}"
    );

    // Chair is completely preserved after privatization!
    let chair_after = server
        .running
        .admin()
        .expect("test host administration")
        .chair(&public_comm())
        .await
        .unwrap();
    assert_eq!(chair_after.chair, Some(agent));
}
