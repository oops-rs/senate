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
use senate_core::{
    Name, Seq, api,
    conference::{
        ConferenceDetail, ConferenceId, ConferenceState, ConferenceSummary, SeatStatus,
        conference_adjourn_path, conference_events_path, conference_path, conference_rsvp_path,
        conference_signoff_path, conference_start_path, conferences_path,
    },
};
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
        roster.agents.push(common::seated("away", "bob"));
        let running = Server::builder(ServerConfig::new(roster, common::tokens()), store.clone())
            .with_administration(sins::Administration::ServicesAndGovernance)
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

    async fn convene(&self, token: &str, seat: &str) -> ConferenceId {
        self.server
            .request(Method::POST, conferences_path(), token)
            .json(&json!({"topic":"Review", "seats":[{"target":seat}]}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<ConferenceSummary>()
            .await
            .unwrap()
            .id
    }

    // Check that a rejected write has no effect on either the room or its log.
    async fn reject_then_admit(&self, id: &ConferenceId, request: RequestBuilder) -> Response {
        let key = format!("conference:{id}");
        let before = self.store.registry_value(&key).await.unwrap().unwrap();
        let stream = id.as_committee_id();
        let head = self.store.head(&stream).await.unwrap();
        let denied = self.send(&request, 1).await;
        assert_eq!(self.store.registry_value(&key).await.unwrap(), Some(before));
        assert_eq!(self.store.head(&stream).await.unwrap(), head);
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

        // Permit identification and the last check before storage. All later
        // lookups fail, including any accidental check for a server-owned note.
        self.send(&request, 2).await.error_for_status().unwrap()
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
                .admin()
                .expect("test host administration")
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
async fn stale_convene_cannot_create_a_room_or_send_an_invite() {
    let f = Fixture::start().await;
    // A seat needs a committee that exists.
    let opens = common::note("hello");
    let opens = f.server.post_event(ALICE, &opens).await;
    assert_eq!(opens.status(), StatusCode::OK);
    let before = f.store.head(&committee()).await.unwrap();
    let create = f
        .server
        .request(Method::POST, conferences_path(), EXPIRING)
        .json(&json!({"topic":"Review", "seats":[{"target":"refund-v2::senator::bob"}]}));
    let denied = f.send(&create, 1).await;
    assert!(f.store.registry("conference:").await.unwrap().is_empty());
    assert_eq!(f.store.head(&committee()).await.unwrap(), before);
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let room: ConferenceSummary = f
        .send(&create, 2)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        f.store.head(&room.id.as_committee_id()).await.unwrap(),
        Seq(1)
    );
    assert_eq!(f.store.head(&committee()).await.unwrap(), Seq(before.0 + 1));
    f.server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_start_cannot_leave_a_room_in_session_without_its_note() {
    let f = Fixture::start().await;
    let id = f.convene(ALICE, "senator::bob").await;
    let start = f
        .server
        .request(Method::POST, &conference_start_path(&id), EXPIRING);
    let room: ConferenceSummary = f.reject_then_admit(&id, start).await.json().await.unwrap();
    assert_eq!(room.state, ConferenceState::InSession);
    assert_eq!(f.store.head(&id.as_committee_id()).await.unwrap(), Seq(2));
    f.server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_rsvp_cannot_take_a_seat_or_reach_quorum() {
    let f = Fixture::start().await;
    let id = f.convene(BOB, "senator::alice").await;
    let attend = f
        .server
        .request(Method::POST, &conference_rsvp_path(&id), EXPIRING)
        .json(&json!({"action":"attend"}));
    let room: ConferenceSummary = f.reject_then_admit(&id, attend).await.json().await.unwrap();
    assert_eq!(room.state, ConferenceState::InSession);
    assert_eq!(f.store.head(&id.as_committee_id()).await.unwrap(), Seq(3));
    f.server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_signoff_cannot_record_a_vote_and_admitted_approval_auto_adjourns() {
    let f = Fixture::start().await;
    let id = f.convene(ALICE, "senator::alice").await;
    let sign = f
        .server
        .request(Method::POST, &conference_signoff_path(&id), EXPIRING)
        .json(&json!({"stance":"approve"}));
    let room: ConferenceSummary = f.reject_then_admit(&id, sign).await.json().await.unwrap();
    assert_eq!(room.state, ConferenceState::Adjourned);
    assert_eq!(f.store.head(&id.as_committee_id()).await.unwrap(), Seq(3));
    f.server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn replaying_a_saved_signoff_needs_fresh_authority_and_publishes_once() {
    let f = Fixture::start().await;
    let id = f.convene(ALICE, "senator::alice").await;
    // Simulate the durable position left by an interrupted publication.
    let key = format!("conference:{id}");
    let mut record = f.store.registry_value(&key).await.unwrap().unwrap();
    record["seats"][0]["signoffs"] = json!([{
        "stance":"abstain", "by":"senator::alice", "updated_at":record["created_at"]
    }]);
    f.store.put_registry(&key, Some(record)).await.unwrap();
    let sign = f
        .server
        .request(Method::POST, &conference_signoff_path(&id), EXPIRING)
        .json(&json!({"stance":"abstain"}));
    let room: ConferenceSummary = f
        .reject_then_admit(&id, sign.try_clone().unwrap())
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(room.seats[0].signoffs.len(), 1);
    assert_eq!(f.store.head(&id.as_committee_id()).await.unwrap(), Seq(2));
    assert_eq!(f.send(&sign, 2).await.status(), StatusCode::OK);
    assert_eq!(f.store.head(&id.as_committee_id()).await.unwrap(), Seq(2));
    f.server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_adjournment_cannot_close_the_room_or_leave_pending_publications() {
    let f = Fixture::start().await;
    let id = f.convene(ALICE, "senator::bob").await;
    let close = f
        .server
        .request(Method::POST, &conference_adjourn_path(&id), EXPIRING)
        .json(&json!({"summary":"done"}));
    let room: ConferenceSummary = f
        .reject_then_admit(&id, close.try_clone().unwrap())
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(room.state, ConferenceState::Adjourned);
    assert_eq!(f.store.head(&id.as_committee_id()).await.unwrap(), Seq(2));

    // Replay after interruption between the last append and registry cleanup.
    let key = format!("conference:{id}");
    let mut record = f.store.registry_value(&key).await.unwrap().unwrap();
    assert!(record.get("publications").is_none());
    let publications = f
        .store
        .read(&id.as_committee_id(), Seq(1), 1)
        .await
        .unwrap();
    record["publications"] = json!(publications);
    f.store.put_registry(&key, Some(record)).await.unwrap();
    f.reject_then_admit(&id, close).await;
    assert_eq!(f.store.head(&id.as_committee_id()).await.unwrap(), Seq(2));
    assert!(
        f.store
            .registry_value(&key)
            .await
            .unwrap()
            .unwrap()
            .get("publications")
            .is_none()
    );
    f.server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn conference_message_checks_the_writer_before_saving_the_floor() {
    let f = Fixture::start().await;
    let id = f.convene(ALICE, "senator::alice").await;
    let post = f
        .server
        .request(Method::POST, &conference_events_path(&id), EXPIRING)
        .json(&json!({"from":"senator::alice", "body":"Hi"}));
    f.reject_then_admit(&id, post).await;
    assert_eq!(f.store.head(&id.as_committee_id()).await.unwrap(), Seq(2));
    let record = f
        .store
        .registry_value(&format!("conference:{id}"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record["floor"]["round"], 1);
    f.server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_revoked_connection_cannot_deliver_an_invite_on_appointment() {
    let f = Fixture::start().await;
    let admin = f.server.running.admin().unwrap();
    // The agent is already connected when it becomes chair.
    admin.set_chair(&committee(), path("agent")).await.unwrap();
    let id = f.convene(BOB, "refund-v2::chair").await;
    let request = f.server.request(Method::GET, &conference_path(&id), ALICE);
    let before: ConferenceDetail = request
        .try_clone()
        .unwrap()
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(before.summary.seats[0].status, SeatStatus::Absent);
    // Reading never sends an invitation, even with an online holder.
    let held = admin
        .open_stream(&committee(), Some(&path("agent")), Some(&name("alice")))
        .await
        .unwrap();
    let head = f.store.head(&committee()).await.unwrap();
    let read: ConferenceDetail = request.send().await.unwrap().json().await.unwrap();
    assert_eq!(read.summary.seats[0].status, SeatStatus::Absent);
    assert_eq!(f.store.head(&committee()).await.unwrap(), head);
    drop(held);
    // Until appointment, the existing holder is a different, offline agent.
    admin.set_chair(&committee(), path("away")).await.unwrap();
    f.auth.remaining.store(isize::MAX, Ordering::SeqCst);
    let mut stream = f
        .server
        .stream_as(EXPIRING, Some("agent"), None, None)
        .await;
    stream.office().await;
    f.auth.remaining.store(0, Ordering::SeqCst);
    admin.set_chair(&committee(), path("agent")).await.unwrap();
    while stream.event().await.is_some() {}
    let invites = || async {
        f.store
            .read(&committee(), Seq::ZERO, 100)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.meta.contains_key(senate_core::meta::CONFERENCE_INVITE))
            .count()
    };
    assert_eq!(invites().await, 0);
    let mut resumed = f.server.stream_as(ALICE, Some("agent"), None, None).await;
    resumed.invitation(Some(&id)).await;
    assert_eq!(invites().await, 1);
    drop(resumed);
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
    assert!(
        !f.server
            .running
            .admin()
            .expect("test host administration")
            .roster_now()
            .knows(&path("new-agent"))
    );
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
            .admin()
            .expect("test host administration")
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
