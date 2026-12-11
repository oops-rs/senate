//! Seat owner collaborator grants at the server: only an authenticated person
//! writes a grant or revocation as a root note; unknown fields, aliases,
//! non-owners, agents, Speaker, Child, >90d expiry, and unauthorized
//! revocations are refused.

#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::Arc;

use chrono::{Duration, Utc};
use common::*;
use reqwest::{Method, StatusCode};
use senate_core::api::AppendResponse;
use senate_core::{
    Address, CommitteeId, EventId, Kind, NewEvent, Principal, PrincipalKind, SeatGrant,
    SeatGrantRevocation, SeatGrantStatus, SeatGrantsPage, Seq, meta,
};
use senate_log::MemoryStore;
use senate_server::TokenConfig;
use serde_json::json;

async fn ok(server: &TestServer, token: &str, event: &NewEvent) -> AppendResponse {
    let response = server.post_event(token, event).await;
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{text}");
    serde_json::from_str(&text).unwrap()
}

async fn refused(server: &TestServer, token: &str, event: &NewEvent) -> (StatusCode, String) {
    let response = server.post_event(token, event).await;
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_ne!(status, StatusCode::OK, "accepted: {text}");
    (status, text)
}

/// alice runs `codex`, bob runs `claude`.
async fn seated_server() -> TestServer {
    let server = TestServer::start().await;
    for (token, agent) in [(ALICE, "codex"), (BOB, "claude")] {
        ok(
            &server,
            token,
            &NewEvent::new(committee(), Kind::Note, agent_addr(agent), "here"),
        )
        .await;
    }
    server
}

fn make_grant(target: &str, granted_by: &str, grantee: &str, days: i64) -> SeatGrant {
    SeatGrant {
        committee: committee(),
        target_seat: path(target),
        granted_by: name(granted_by),
        grantee: name(grantee),
        include_their_agents: false,
        expires_at: Some(Utc::now() + Duration::days(days)),
        note: Some("collaborate".into()),
    }
}

fn grant_note(from: Address, grant: &SeatGrant) -> NewEvent {
    NewEvent::new(grant.committee.clone(), Kind::Note, from, "seat grant")
        .with_meta(meta::SEAT_GRANT, grant.value())
}

fn revoke_note(from: Address, grant_id: EventId, reason: Option<&str>) -> NewEvent {
    let rev = SeatGrantRevocation {
        grant_id,
        reason: reason.map(str::to_owned),
    };
    NewEvent::new(committee(), Kind::Note, from, "revoke seat grant")
        .with_meta(meta::SEAT_GRANT_REVOKE, rev.value())
}

#[tokio::test]
async fn owner_grants_and_owner_or_grantee_revokes_and_endpoint_folds() {
    let server = seated_server().await;
    let g1 = make_grant("codex", "alice", "bob", 30);
    let stored1 = ok(&server, ALICE, &grant_note(person_addr("alice"), &g1))
        .await
        .event;
    assert_eq!(SeatGrant::of(&stored1), Some(g1.clone()));

    let g2 = make_grant("codex", "alice", "carol", 30);
    let stored2 = ok(&server, ALICE, &grant_note(person_addr("alice"), &g2))
        .await
        .event;

    // Unrelated third party carol cannot revoke bob's grant (403).
    let (status, text) = refused(
        &server,
        CAROL,
        &revoke_note(person_addr("carol"), stored1.id.clone(), None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");

    // Owner alice revokes g1.
    ok(
        &server,
        ALICE,
        &revoke_note(person_addr("alice"), stored1.id.clone(), Some("done")),
    )
    .await;

    // Grantee carol self-renounces g2.
    ok(
        &server,
        CAROL,
        &revoke_note(person_addr("carol"), stored2.id.clone(), Some("renounce")),
    )
    .await;

    // GET /v1/committees/{committee}/seat-grants returns folded records.
    let resp = server
        .request(
            Method::GET,
            &senate_core::api::seat_grants_path(&committee()),
            ALICE,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let page: SeatGrantsPage = resp.json().await.unwrap();
    assert_eq!(page.grants.len(), 2);
    let now = Utc::now();
    assert_eq!(page.grants[0].grant_id, stored1.id);
    assert_eq!(page.grants[0].status(now), SeatGrantStatus::Revoked);
    assert_eq!(page.grants[0].revoked.as_ref().unwrap().by, name("alice"));
    assert_eq!(page.grants[1].grant_id, stored2.id);
    assert_eq!(page.grants[1].status(now), SeatGrantStatus::Revoked);
    assert_eq!(page.grants[1].revoked.as_ref().unwrap().by, name("carol"));
}

#[tokio::test]
async fn agents_speaker_and_non_owners_are_forbidden_403() {
    let server = TestServer::start_configured(Arc::new(MemoryStore::new()), |config| {
        config.roster.speaker = Some(path("codex").into());
        config.roster.agents.push(seated("codex", "alice"));
        config.roster.agents.push(seated("claude", "bob"));
        config
            .roster
            .principals
            .push(Principal::of_kind(name("svc"), PrincipalKind::Service));
        config
            .tokens
            .push(TokenConfig::with_token(name("svc"), "svc-tok"));
    })
    .await;

    // Agent self-grant rejected (403).
    let g = make_grant("codex", "alice", "bob", 30);
    let (status, text) = refused(&server, ALICE, &grant_note(agent_addr("codex"), &g)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");

    // Speaker writing seat_grant rejected (403).
    let (status, text) = refused(&server, ALICE, &grant_note(Address::Speaker, &g)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");

    // Speaker proxying on_behalf_of alice rejected (403).
    let proxied = grant_note(Address::Speaker, &g).on_behalf_of(person_addr("alice"));
    let (status, text) = refused(&server, ALICE, &proxied).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");

    // Non-owner bob cannot grant alice's seat codex (no transitive delegation, 403).
    let g_bob = make_grant("codex", "bob", "carol", 30);
    let (status, text) = refused(&server, BOB, &grant_note(person_addr("bob"), &g_bob)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");

    // Person writing granted_by of someone else rejected (403).
    let (status, text) = refused(&server, BOB, &grant_note(person_addr("bob"), &g)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");

    // Service principal cannot write a seat grant (403).
    let g_svc = make_grant("codex", "svc", "bob", 30);
    let (status, text) = refused(&server, "svc-tok", &grant_note(person_addr("svc"), &g_svc)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");

    // Child Senate cannot write a seat grant or revocation (403).
    let child_reg = server
        .request(
            Method::PUT,
            &senate_core::api::child_path(&name("north-desk")),
            ALICE,
        )
        .json(&json!({ "speaker": "/senate::senator::alice" }))
        .send()
        .await
        .unwrap();
    assert_eq!(child_reg.status(), StatusCode::OK);
    let child_addr = Address::child(name("north-desk"), committee());
    let (status, text) = refused(&server, ALICE, &grant_note(child_addr.clone(), &g)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");

    // Valid grant by alice, then agent, Speaker and Child attempt to revoke it (403).
    let stored = ok(&server, ALICE, &grant_note(person_addr("alice"), &g))
        .await
        .event;
    let (status, text) = refused(
        &server,
        ALICE,
        &revoke_note(agent_addr("codex"), stored.id.clone(), None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    let (status, text) = refused(
        &server,
        ALICE,
        &revoke_note(Address::Speaker, stored.id.clone(), None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    let (status, text) = refused(
        &server,
        ALICE,
        &revoke_note(child_addr, stored.id.clone(), None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
}

#[tokio::test]
async fn unknown_fields_aliases_bounds_and_wrong_committee_rejected() {
    let server = seated_server().await;
    // Seat a session-shaped agent primary ID and give it alias `main` on refund-v2.
    ok(
        &server,
        ALICE,
        &NewEvent::new(committee(), Kind::Note, agent_addr("codex-01a2"), "here"),
    )
    .await;
    let alias_resp = server
        .request(Method::PUT, "/v1/aliases/codex-01a2", ALICE)
        .json(&json!({ "committee": "refund-v2", "alias": "main" }))
        .send()
        .await
        .unwrap();
    assert_eq!(alias_resp.status(), StatusCode::OK);

    // Unknown field in SEAT_GRANT rejected (400).
    let mut raw = make_grant("codex", "alice", "bob", 30).value();
    raw["extra"] = json!("nope");
    let bad_unknown = NewEvent::new(committee(), Kind::Note, person_addr("alice"), "bad")
        .with_meta(meta::SEAT_GRANT, raw);
    assert_eq!(
        refused(&server, ALICE, &bad_unknown).await.0,
        StatusCode::BAD_REQUEST
    );

    // Unknown field in SEAT_GRANT_REVOKE rejected (400).
    let bad_rev = NewEvent::new(committee(), Kind::Note, person_addr("alice"), "bad").with_meta(
        meta::SEAT_GRANT_REVOKE,
        json!({ "grant_id": EventId::new(), "extra": 1 }),
    );
    assert_eq!(
        refused(&server, ALICE, &bad_rev).await.0,
        StatusCode::BAD_REQUEST
    );

    // >90 days expiry rejected (400).
    let too_long = SeatGrant {
        expires_at: Some(Utc::now() + Duration::days(90) + Duration::minutes(1)),
        ..make_grant("codex", "alice", "bob", 30)
    };
    assert_eq!(
        refused(&server, ALICE, &grant_note(person_addr("alice"), &too_long))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );

    // Past expiry rejected (400).
    let past = SeatGrant {
        expires_at: Some(Utc::now() - Duration::seconds(1)),
        ..make_grant("codex", "alice", "bob", 30)
    };
    assert_eq!(
        refused(&server, ALICE, &grant_note(person_addr("alice"), &past))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );

    // Alias as target_seat rejected (400).
    let alias_grant = make_grant("main", "alice", "bob", 30);
    let (status, text) = refused(
        &server,
        ALICE,
        &grant_note(person_addr("alice"), &alias_grant),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("primary name"), "{text}");

    // Person as target_seat rejected (400).
    let person_target = make_grant("bob", "alice", "carol", 30);
    assert_eq!(
        refused(
            &server,
            ALICE,
            &grant_note(person_addr("alice"), &person_target)
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    // Agent as grantee rejected (400).
    let agent_grantee = make_grant("codex", "alice", "claude", 30);
    assert_eq!(
        refused(
            &server,
            ALICE,
            &grant_note(person_addr("alice"), &agent_grantee)
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    // Mismatched committee rejected (400).
    let other_comm = SeatGrant {
        committee: CommitteeId::new("other").unwrap(),
        ..make_grant("codex", "alice", "bob", 30)
    };
    let wrong_comm_ev = NewEvent::new(committee(), Kind::Note, person_addr("alice"), "bad")
        .with_meta(meta::SEAT_GRANT, other_comm.value());
    assert_eq!(
        refused(&server, ALICE, &wrong_comm_ev).await.0,
        StatusCode::BAD_REQUEST
    );

    // Thread reply rejected (400).
    let root = server.append("some thread").await;
    let in_thread = grant_note(
        person_addr("alice"),
        &make_grant("codex", "alice", "bob", 30),
    )
    .in_thread(root.seq);
    assert_eq!(
        refused(&server, ALICE, &in_thread).await.0,
        StatusCode::BAD_REQUEST
    );

    // Non-Note kind rejected (400).
    let as_req = NewEvent::new(committee(), Kind::Request, person_addr("alice"), "bad").with_meta(
        meta::SEAT_GRANT,
        make_grant("codex", "alice", "bob", 30).value(),
    );
    assert_eq!(
        refused(&server, ALICE, &as_req).await.0,
        StatusCode::BAD_REQUEST
    );

    // Revoking non-existent grant_id rejected (400).
    assert_eq!(
        refused(
            &server,
            ALICE,
            &revoke_note(person_addr("alice"), EventId::new(), None),
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    // Revoking a grant from another committee rejected (400).
    let stored = ok(
        &server,
        ALICE,
        &grant_note(
            person_addr("alice"),
            &make_grant("codex", "alice", "bob", 30),
        ),
    )
    .await
    .event;
    let rev_other = NewEvent::new(
        CommitteeId::new("other").unwrap(),
        Kind::Note,
        person_addr("alice"),
        "revoke",
    )
    .with_meta(
        meta::SEAT_GRANT_REVOKE,
        SeatGrantRevocation {
            grant_id: stored.id,
            reason: None,
        }
        .value(),
    );
    assert_eq!(
        refused(&server, ALICE, &rev_other).await.0,
        StatusCode::BAD_REQUEST
    );

    // Dummy use of Seq to keep imports clean if needed.
    let _ = Seq(1);
}

#[tokio::test]
async fn server_accepts_permanent_seat_grant_and_allows_revoke() {
    let server = seated_server().await;
    let perm = SeatGrant {
        expires_at: None,
        ..make_grant("codex", "alice", "bob", 30)
    };
    let stored = ok(&server, ALICE, &grant_note(person_addr("alice"), &perm))
        .await
        .event;

    let page: SeatGrantsPage = server
        .client
        .get(server.url(&format!("/v1/committees/{}/seat-grants", committee())))
        .bearer_auth(ALICE)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rec = page
        .grants
        .iter()
        .find(|r| r.grant_id == stored.id)
        .unwrap();
    assert_eq!(rec.grant.expires_at, None);
    assert_eq!(
        rec.status(Utc::now() + Duration::days(3650)),
        SeatGrantStatus::Active
    );

    // Non-owner still cannot issue a permanent grant (403).
    let bad_owner = SeatGrant {
        expires_at: None,
        ..make_grant("codex", "bob", "carol", 30)
    };
    assert_eq!(
        refused(&server, BOB, &grant_note(person_addr("bob"), &bad_owner))
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    // Grantee or owner can revoke the permanent grant.
    ok(
        &server,
        BOB,
        &revoke_note(
            person_addr("bob"),
            stored.id.clone(),
            Some("no longer needed"),
        ),
    )
    .await;
    let page2: SeatGrantsPage = server
        .client
        .get(server.url(&format!("/v1/committees/{}/seat-grants", committee())))
        .bearer_auth(ALICE)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rec2 = page2
        .grants
        .iter()
        .find(|r| r.grant_id == stored.id)
        .unwrap();
    assert_eq!(rec2.status(Utc::now()), SeatGrantStatus::Revoked);
}
