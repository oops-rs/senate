//! A bearer is rechecked at write admission and before releasing a stream frame.
#![allow(clippy::unwrap_used)]
#[path = "support/common.rs"]
mod common;
use common::{ALICE, TestServer, committee, name, person_addr};
use reqwest::{Method, StatusCode};
use senate_core::{
    EventId, Kind, Name, NewEvent, Principal, Seq,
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
    /// The token whose lookups `pause` and `pause_at` count; Alice's if unset.
    watched: std::sync::Mutex<Option<&'static str>>,
    /// Bob's lookups so far, and after how many his token stops working
    /// (`0`: never).
    bob_calls: AtomicUsize,
    bob_until: AtomicUsize,
    observed: Notify,
    resume: Notify,
}
#[async_trait::async_trait]
impl Authenticate for Directory {
    async fn authenticate(&self, token: &str) -> Option<Name> {
        if token == "robot" {
            return Some(name("robot"));
        }
        let person = match token {
            common::BOB => {
                let call = self.bob_calls.fetch_add(1, Ordering::SeqCst) + 1;
                let until = self.bob_until.load(Ordering::SeqCst);
                if until != 0 && call > until {
                    return None;
                }
                name("bob")
            }
            common::CAROL => name("carol"),
            ALICE if !self.revoked.load(Ordering::SeqCst) => name("alice"),
            _ => return None,
        };
        let watched = self.watched.lock().unwrap().unwrap_or(ALICE);
        if token == watched
            && (self.pause.swap(false, Ordering::SeqCst)
                || self.call.fetch_add(1, Ordering::SeqCst) + 1
                    == self.pause_at.load(Ordering::SeqCst))
        {
            self.observed.notify_one();
            self.resume.notified().await;
        }
        Some(person)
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
    .with_administration(sins::Administration::ServicesAndGovernance)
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
    assert_eq!(
        s.running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        Seq::ZERO
    );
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
            .admin()
            .expect("test host administration")
            .set_principals(vec![Principal::new(name("bob"))])
            .await
            .unwrap();
    }
    s.running
        .admin()
        .expect("test host administration")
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
            assert_eq!(
                s.running
                    .admin()
                    .expect("test host administration")
                    .head(&committee())
                    .await
                    .unwrap(),
                seq
            );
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
    assert_eq!(
        s.running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        note.seq
    );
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
    s.running
        .admin()
        .expect("test host administration")
        .append(common::note("public"))
        .await
        .unwrap();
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
            .admin()
            .expect("test host administration")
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

#[tokio::test]
async fn replacing_a_delegate_while_the_first_frame_is_pending_stops_the_room_stream() {
    use senate_core::conference::{
        ConferenceRsvpAction, ConferenceSeatInput, ConferenceSummary, CreateConferenceRequest,
        conference_rsvp_path, conference_stream_path, conferences_path,
    };
    use senate_core::{Address, CommitteeId, Locator};
    let (auth, s) = start().await;
    let senate = CommitteeId::new("senate").unwrap();
    let commons = CommitteeId::new("commons").unwrap();
    for (committee, token, person) in [
        (&senate, common::BOB, "bob"),
        (&commons, common::CAROL, "carol"),
    ] {
        s.post_event(
            token,
            &NewEvent::new(
                committee.clone(),
                Kind::Request,
                person_addr(person),
                "setup",
            ),
        )
        .await
        .error_for_status()
        .unwrap();
        s.request(Method::PUT, &senate_core::api::chair_path(committee), token)
            .json(&senate_core::api::SetChair {
                senator: common::path(person),
            })
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    let room: ConferenceSummary = s
        .request(Method::POST, conferences_path(), ALICE)
        .json(&CreateConferenceRequest {
            profile: None,
            review: Default::default(),
            topic: "release".into(),
            seats: [&senate, &commons]
                .into_iter()
                .map(|c| ConferenceSeatInput {
                    target: Locator::on(c.clone(), Address::Chair),
                })
                .collect(),
            linked_threads: vec![],
            from: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let rsvp = |token: &'static str, action: ConferenceRsvpAction| {
        s.request(Method::POST, &conference_rsvp_path(&room.id), token)
            .json(&action)
            .send()
    };
    rsvp(
        common::BOB,
        ConferenceRsvpAction::Attend {
            target: Some(Locator::on(senate.clone(), Address::Chair)),
            participant: None,
        },
    )
    .await
    .unwrap()
    .error_for_status()
    .unwrap();
    rsvp(
        common::CAROL,
        ConferenceRsvpAction::Delegate {
            target: Some(Locator::on(commons.clone(), Address::Chair)),
            senator: Address::Senator(common::path("commons-delegate")),
            delegated_by: None,
            brief: None,
            ephemeral: true,
        },
    )
    .await
    .unwrap()
    .error_for_status()
    .unwrap();

    // Extractor, Watch admission, then the first (office) frame.
    *auth.watched.lock().unwrap() = Some(common::CAROL);
    auth.call.store(0, Ordering::SeqCst);
    auth.pause_at.store(3, Ordering::SeqCst);
    let reader = async {
        s.request(
            Method::GET,
            &conference_stream_path(&room.id),
            common::CAROL,
        )
        .query(&[("senator", "commons-delegate")])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap()
    };
    let replace = async {
        auth.observed.notified().await;
        rsvp(
            common::CAROL,
            ConferenceRsvpAction::Attend {
                target: Some(Locator::on(commons.clone(), Address::Chair)),
                participant: None,
            },
        )
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
        auth.resume.notify_one();
    };
    let (bytes, ()) = tokio::time::timeout(common::WAIT, async { tokio::join!(reader, replace) })
        .await
        .unwrap();
    assert!(bytes.is_empty(), "{}", String::from_utf8_lossy(&bytes));
    s.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_admitted_answer_is_relayed_even_if_its_bearer_is_revoked_right_after() {
    use senate_core::{Address, CommitteeId, Origin};
    let mut roster = common::roster();
    roster.speaker = Some("senator::alice".parse().unwrap());
    roster.agents = vec![
        common::seated("claude", "alice"),
        common::seated("codex", "bob"),
    ];
    roster.secretaries = [(common::path("alice"), vec![common::path("claude")])]
        .into_iter()
        .collect();
    let (auth, server) = start_with_roster(roster).await;
    let ledger = CommitteeId::new("ledger").unwrap();
    let s = &server;
    let post = |token: &'static str, event: NewEvent| async move {
        let response = s.post_event(token, &event).await;
        assert_eq!(response.status(), StatusCode::OK);
        response.json::<AppendResponse>().await.unwrap()
    };
    post(
        ALICE,
        NewEvent::new(ledger.clone(), Kind::Note, person_addr("alice"), "opens"),
    )
    .await;
    let asked = post(
        ALICE,
        NewEvent::new(
            committee(),
            Kind::Question,
            person_addr("claude"),
            "frozen?",
        ),
    )
    .await
    .event;
    let origin = Origin {
        locator: "/senate::refund-v2::senator::claude".parse().unwrap(),
        thread: asked.seq,
    };
    let forwarded = post(
        ALICE,
        NewEvent::new(ledger.clone(), Kind::Question, Address::Speaker, "frozen?")
            .to(common::agent_addr("codex"))
            .with_meta(meta::ORIGIN, origin.value()),
    )
    .await
    .event;
    let answer = NewEvent::new(
        ledger.clone(),
        Kind::Answer,
        common::agent_addr("codex"),
        "since Monday",
    )
    .in_thread(forwarded.seq)
    .to(Address::Speaker);
    let relayed = || async {
        s.running
            .admin()
            .expect("test host administration")
            .thread(&committee(), asked.seq)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == Kind::Answer)
            .count()
    };

    // Bob's token works for the answer's own admission, then no longer.
    auth.bob_until.store(
        auth.bob_calls.load(Ordering::SeqCst) + ANSWER_LOOKUPS,
        Ordering::SeqCst,
    );
    assert!(!post(common::BOB, answer.clone()).await.duplicate);
    assert_eq!(
        relayed().await,
        1,
        "a server-owned consequence of an admitted answer"
    );

    auth.bob_until.store(0, Ordering::SeqCst);
    assert!(post(common::BOB, answer).await.duplicate);
    assert_eq!(relayed().await, 1);
    server.running.shutdown().await.unwrap();
}

/// The extractor's, then admission at the ledger's writer.
const ANSWER_LOOKUPS: usize = 2;

#[tokio::test]
async fn a_proxy_withdrawn_while_the_writer_checks_the_bearer_refuses_the_forward() {
    use senate_core::{ExecutionAuthMode, ExecutionAuthPayload};
    let mut roster = common::roster();
    roster.speaker = Some("senator::alice".parse().unwrap());
    roster.agents = vec![
        common::seated("claude", "alice"),
        common::seated("aider", "alice"),
        common::seated("codex", "bob"),
    ];
    roster.secretaries = [(
        common::path("alice"),
        vec![common::path("claude"), common::path("codex")],
    )]
    .into_iter()
    .collect();
    let (auth, s) = start_with_roster(roster).await;
    let root = s
        .post_event(
            ALICE,
            &NewEvent::new(committee(), Kind::Request, person_addr("alice"), "review")
                .to(common::agent_addr("aider")),
        )
        .await
        .error_for_status()
        .unwrap()
        .json::<AppendResponse>()
        .await
        .unwrap()
        .event;
    let route = senate_core::api::secretaries_of_path(&common::path("alice"));
    let grant = |expires_at: String| {
        serde_json::json!({
            "secretaries": ["claude"],
            "execution_proxies": [{ "secretary": "claude", "expires_at": expires_at }]
        })
    };
    let set = |expires_at: String| {
        s.request(Method::PUT, &route, ALICE)
            .json(&grant(expires_at))
            .send()
    };
    set((chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339())
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let forward = |id| {
        ThreadOperation::Forward {
            to: "senator::codex".parse().unwrap(),
            authorize: true,
            note: None,
        }
        .append_command(committee(), person_addr("claude"), root.seq, id)
    };
    let head = s
        .running
        .admin()
        .expect("test host administration")
        .head(&committee())
        .await
        .unwrap();

    auth.call.store(0, Ordering::SeqCst);
    auth.pause_at.store(FORWARD_ADMISSION, Ordering::SeqCst);
    let command = forward(EventId::new());
    let write = s.post_event(ALICE, &command);
    let withdraw = async {
        auth.observed.notified().await;
        set("2020-01-01T00:00:00Z".into())
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        auth.resume.notify_one();
    };
    let (response, ()) =
        tokio::time::timeout(common::WAIT, async { tokio::join!(write, withdraw) })
            .await
            .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        s.running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        head
    );

    // A grant made again admits a fresh forward, under the same proxy.
    auth.pause_at.store(0, Ordering::SeqCst);
    set((chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339())
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let stored = s
        .post_event(ALICE, &forward(EventId::new()))
        .await
        .error_for_status()
        .unwrap()
        .json::<AppendResponse>()
        .await
        .unwrap()
        .event;
    assert!(matches!(
        ExecutionAuthPayload::of(&stored).unwrap().mode,
        ExecutionAuthMode::SecretaryProxy { .. }
    ));
    s.running.shutdown().await.unwrap();
}

/// The extractor's lookup, then admission at the committee's writer.
const FORWARD_ADMISSION: usize = 2;

fn office_of_alice() -> senate_core::RosterConfig {
    let mut roster = common::roster();
    roster.speaker = Some("senator::alice".parse().unwrap());
    roster.agents = vec![
        common::seated("claude", "alice"),
        common::seated("aider", "alice"),
        common::seated("codex", "bob"),
    ];
    roster.secretaries = [(common::path("alice"), vec![common::path("claude")])]
        .into_iter()
        .collect();
    roster
}

async fn set_desk(s: &TestServer, secretaries: &[&str], proxy_until: Option<String>) {
    let proxies: Vec<_> = proxy_until
        .into_iter()
        .map(|until| serde_json::json!({ "secretary": "claude", "expires_at": until }))
        .collect();
    s.request(
        Method::PUT,
        &senate_core::api::secretaries_of_path(&common::path("alice")),
        ALICE,
    )
    .json(&serde_json::json!({
        "secretaries": secretaries,
        "execution_proxies": proxies,
    }))
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap();
}

fn in_an_hour() -> Option<String> {
    Some((chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339())
}

#[tokio::test]
async fn a_proxy_withdrawn_during_admission_also_refuses_a_proxy_refusal() {
    let (auth, s) = start_with_roster(office_of_alice()).await;
    let root = s
        .post_event(
            ALICE,
            &NewEvent::new(committee(), Kind::Request, person_addr("alice"), "review")
                .to(common::agent_addr("aider")),
        )
        .await
        .error_for_status()
        .unwrap()
        .json::<AppendResponse>()
        .await
        .unwrap()
        .event;
    set_desk(&s, &["claude"], in_an_hour()).await;
    let decide = |refuse| {
        ThreadOperation::Authorize { refuse }.append_command(
            committee(),
            person_addr("claude"),
            root.seq,
            EventId::new(),
        )
    };
    let head = s
        .running
        .admin()
        .expect("test host administration")
        .head(&committee())
        .await
        .unwrap();

    auth.call.store(0, Ordering::SeqCst);
    auth.pause_at.store(FORWARD_ADMISSION, Ordering::SeqCst);
    let refusal = decide(true);
    let write = s.post_event(ALICE, &refusal);
    let withdraw = async {
        auth.observed.notified().await;
        set_desk(&s, &["claude"], Some("2020-01-01T00:00:00Z".into())).await;
        auth.resume.notify_one();
    };
    let (response, ()) =
        tokio::time::timeout(common::WAIT, async { tokio::join!(write, withdraw) })
            .await
            .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        s.running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        head
    );

    // No final refusal stands in the way of a later, valid approval.
    auth.pause_at.store(0, Ordering::SeqCst);
    set_desk(&s, &["claude"], in_an_hour()).await;
    s.post_event(ALICE, &decide(false))
        .await
        .error_for_status()
        .unwrap();
    s.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_office_withdrawn_during_admission_refuses_a_seat_change_for_another_owner() {
    use senate_core::api::{SetCommitteeSeat, committee_seat_path};
    let (auth, s) = start_with_roster(office_of_alice()).await;
    s.post_event(
        ALICE,
        &NewEvent::new(committee(), Kind::Note, person_addr("alice"), "opens"),
    )
    .await
    .error_for_status()
    .unwrap();
    let seat = |id| SetCommitteeSeat {
        senator: common::path("codex"),
        action: senate_core::CommitteeSeatAction::Join,
        id,
        acted_by: Some(common::path("claude")),
        duty: None,
        keep_alias: false,
    };
    let head = s
        .running
        .admin()
        .expect("test host administration")
        .head(&committee())
        .await
        .unwrap();

    auth.call.store(0, Ordering::SeqCst);
    auth.pause_at.store(SEAT_ADMISSION, Ordering::SeqCst);
    let write = s
        .request(Method::PUT, &committee_seat_path(&committee()), ALICE)
        .json(&seat(EventId::new()))
        .send();
    let withdraw = async {
        auth.observed.notified().await;
        set_desk(&s, &[], None).await;
        auth.resume.notify_one();
    };
    let (response, ()) =
        tokio::time::timeout(common::WAIT, async { tokio::join!(write, withdraw) })
            .await
            .unwrap();
    let response = response.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(
        response.text().await.unwrap().contains("no longer current"),
        "refused for the lapsed grant, not the bearer"
    );
    assert_eq!(
        s.running
            .admin()
            .expect("test host administration")
            .head(&committee())
            .await
            .unwrap(),
        head
    );

    auth.pause_at.store(0, Ordering::SeqCst);
    set_desk(&s, &["claude"], None).await;
    s.request(Method::PUT, &committee_seat_path(&committee()), ALICE)
        .json(&seat(EventId::new()))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    s.running.shutdown().await.unwrap();
}

/// The extractor's lookup, then the guarded seat command at the writer.
const SEAT_ADMISSION: usize = 2;

#[tokio::test]
async fn a_named_stream_unseated_while_its_first_frame_is_pending_ends_there_even_if_seated_again()
{
    use senate_core::api::{SetCommitteeSeat, committee_seat_path};
    let mut roster = common::roster();
    roster.agents = vec![common::seated("claude", "alice")];
    let (auth, s) = start_with_roster(roster).await;
    s.post_event(
        ALICE,
        &NewEvent::new(
            committee(),
            Kind::Note,
            common::agent_addr("claude"),
            "seated",
        ),
    )
    .await
    .error_for_status()
    .unwrap();

    auth.call.store(0, Ordering::SeqCst);
    auth.pause_at.store(NAMED_FIRST_FRAME, Ordering::SeqCst);
    let reader = async {
        s.request(Method::GET, &api_stream(), ALICE)
            .query(&[("senator", "claude")])
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap()
    };
    let unseat = async {
        auth.observed.notified().await;
        s.request(Method::PUT, &committee_seat_path(&committee()), ALICE)
            .json(&SetCommitteeSeat {
                senator: common::path("claude"),
                action: senate_core::CommitteeSeatAction::Unseat,
                id: EventId::new(),
                acted_by: None,
                duty: None,
                keep_alias: false,
            })
            .send()
            .await
            .unwrap();
        // Seated again before the old connection resumes: it still ends at
        // its unseating, while a new connection may read that as history.
        s.request(Method::PUT, &committee_seat_path(&committee()), ALICE)
            .json(&SetCommitteeSeat {
                senator: common::path("claude"),
                action: senate_core::CommitteeSeatAction::Join,
                id: EventId::new(),
                acted_by: None,
                duty: None,
                keep_alias: false,
            })
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        s.running
            .admin()
            .expect("test host administration")
            .append(NewEvent::new(
                committee(),
                Kind::Note,
                person_addr("bob"),
                "after the unseating",
            ))
            .await
            .unwrap();
        auth.resume.notify_one();
    };
    let (bytes, ()) = tokio::time::timeout(common::WAIT, async { tokio::join!(reader, unseat) })
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(!text.contains("after the unseating"), "{text}");
    s.running.shutdown().await.unwrap();
}

fn api_stream() -> String {
    senate_core::api::stream_path(&committee())
}

/// Extractor, Watch admission, then the release of the first (office) frame.
const NAMED_FIRST_FRAME: usize = 3;
