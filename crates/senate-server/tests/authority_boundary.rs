//! A bearer is rechecked at write admission and before releasing a stream frame.
#![allow(clippy::unwrap_used)]
#[path = "support/common.rs"]
mod common;
use common::{ALICE, TestServer, committee, name, person_addr};
use reqwest::{Method, StatusCode};
use senate_core::{
    EventId, Hub, Kind, Name, NewEvent, Principal, Seq,
    api::{AppendResponse, ThreadOperation},
    meta,
    roster::PrincipalKind,
};
use senate_server::{Authenticate, Server, ServerConfig};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::Notify;

#[derive(Default)]
struct Directory {
    revoked: AtomicBool,
    pause: AtomicBool,
    call: AtomicUsize,
    pause_at: AtomicUsize,
    observed: Notify,
    resume: Notify,
}
#[async_trait::async_trait]
impl Authenticate for Directory {
    async fn authenticate(&self, token: &str) -> Option<Name> {
        if token == "robot" {
            return Some(name("robot"));
        }
        if token == common::BOB {
            return Some(name("bob"));
        }
        if token != ALICE || self.revoked.load(Ordering::SeqCst) {
            return None;
        }
        if self.pause.swap(false, Ordering::SeqCst)
            || self.call.fetch_add(1, Ordering::SeqCst) + 1 == self.pause_at.load(Ordering::SeqCst)
        {
            self.observed.notify_one();
            self.resume.notified().await;
        }
        Some(name("alice"))
    }
}
async fn start() -> (Arc<Directory>, TestServer) {
    start_with_roster(common::roster()).await
}

async fn start_with_roster(mut roster: senate_core::RosterConfig) -> (Arc<Directory>, TestServer) {
    let directory = Arc::new(Directory::default());
    let mut robot = Principal::new(name("robot"));
    robot.kind = PrincipalKind::Service;
    roster.principals.push(robot);
    let running = Server::builder(
        ServerConfig::new(roster, common::tokens()),
        Arc::new(senate_log::MemoryStore::new()),
    )
    .auth(directory.clone())
    .start()
    .await
    .unwrap();
    (
        directory,
        TestServer {
            running,
            client: reqwest::Client::new(),
        },
    )
}

#[tokio::test]
async fn stale_lookup_cannot_authorize_a_later_write() {
    let (auth, s) = start().await;
    let note = NewEvent::new(committee(), Kind::Note, person_addr("alice"), "pending");
    auth.pause.store(true, Ordering::SeqCst);
    let (response, ()) = tokio::join!(s.post_event(ALICE, &note), async {
        auth.observed.notified().await;
        auth.revoked.store(true, Ordering::SeqCst);
        auth.resume.notify_one();
    });
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(s.running.hub.head(&committee()).await.unwrap(), Seq::ZERO);
    assert_eq!(
        s.post_event(ALICE, &note).await.status(),
        StatusCode::UNAUTHORIZED
    );
    auth.revoked.store(false, Ordering::SeqCst);
    assert!(s.post_event(ALICE, &note).await.status().is_success());
    s.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn revoked_stream_ends_before_next_event() {
    stream_revocation(true).await;
}

#[tokio::test]
async fn removal_from_the_roster_also_ends_a_stream_with_a_valid_token() {
    stream_revocation(false).await;
}

async fn stream_revocation(revoke_token: bool) {
    use eventsource_stream::Eventsource;
    use futures::StreamExt;
    let (auth, s) = start().await;
    let path = senate_core::api::stream_path(&committee());
    let mut feed = s
        .request(Method::GET, &path, ALICE)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes_stream()
        .eventsource();
    let time = std::time::Duration::from_secs(5);
    tokio::time::timeout(time, feed.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    if revoke_token {
        auth.revoked.store(true, Ordering::SeqCst);
    } else {
        s.running
            .hub
            .set_principals(vec![Principal::new(name("bob"))])
            .await
            .unwrap();
    }
    s.running
        .hub
        .append(NewEvent::new(
            committee(),
            Kind::Note,
            person_addr("bob"),
            "after",
        ))
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(time, feed.next())
            .await
            .unwrap()
            .is_none()
    );
    s.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn service_can_route_only_its_threads_without_execution_authority() {
    let (_, s) = start().await;
    for (recipient, allowed) in [("bob", false), ("robot", true)] {
        let root = NewEvent::new(committee(), Kind::Question, person_addr("alice"), "where?")
            .to(person_addr(recipient));
        let seq = s
            .post_event(ALICE, &root)
            .await
            .json::<AppendResponse>()
            .await
            .unwrap()
            .event
            .seq;
        let cmd = ThreadOperation::Assign {
            to: "senator::alice".parse().unwrap(),
        }
        .append_command(committee(), person_addr("robot"), seq, EventId::new());
        let result = s.post_event("robot", &cmd).await;
        if allowed {
            let status = result.json::<AppendResponse>().await.unwrap().event;
            assert_eq!(status.kind, Kind::Status);
            assert!(status.meta.contains_key(meta::THREAD_ASSIGNEE));
            assert!(!status.meta.contains_key(meta::EXECUTION_AUTH));
        } else {
            assert_eq!(result.status(), StatusCode::FORBIDDEN);
            assert_eq!(s.running.hub.head(&committee()).await.unwrap(), seq);
        }
    }
    s.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn revoked_speaker_cannot_archive_after_a_stale_lookup() {
    let mut roster = common::roster();
    roster.speaker = Some("senator::alice".parse().unwrap());
    let (auth, s) = start_with_roster(roster).await;
    let note = s.append("initial").await;
    let url = senate_core::api::committee_archive_path(&committee());
    let change = senate_core::api::SetCommitteeArchive {
        archived: true,
        id: EventId::new(),
    };
    let archive = || s.request(Method::PUT, &url, ALICE).json(&change).send();
    auth.pause.store(true, Ordering::SeqCst);
    let (result, ()) = tokio::join!(archive(), async {
        auth.observed.notified().await;
        auth.revoked.store(true, Ordering::SeqCst);
        auth.resume.notify_one();
    });
    assert_eq!(result.unwrap().status(), StatusCode::UNAUTHORIZED);
    assert_eq!(s.running.hub.head(&committee()).await.unwrap(), note.seq);
    auth.revoked.store(false, Ordering::SeqCst);
    assert!(archive().await.unwrap().status().is_success());
    s.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn privatizing_while_the_first_frame_is_pending_also_stops_replay() {
    use senate_core::api;
    let mut roster = common::roster();
    roster.speaker = Some("senator::bob".parse().unwrap());
    let (auth, s) = start_with_roster(roster).await;
    s.running.hub.append(common::note("public")).await.unwrap();
    // Extractor, Watch admission, initial office frame.
    auth.pause_at.store(3, Ordering::SeqCst);
    let reader = async {
        s.request(Method::GET, &api::stream_path(&committee()), ALICE)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap()
    };
    let change = async {
        auth.observed.notified().await;
        let vis = api::SetCommitteeVisibility {
            private: true,
            members: Some(vec![name("bob")]),
            id: EventId::new(),
        };
        s.request(
            Method::PUT,
            &api::committee_visibility_path(&committee()),
            common::BOB,
        )
        .json(&vis)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
        s.running
            .hub
            .append(NewEvent::new(
                committee(),
                Kind::Note,
                person_addr("bob"),
                "after",
            ))
            .await
            .unwrap();
        auth.resume.notify_one();
    };
    let (bytes, ()) = tokio::time::timeout(common::WAIT, async { tokio::join!(reader, change) })
        .await
        .unwrap();
    assert!(bytes.is_empty());
    s.running.shutdown().await.unwrap();
}
