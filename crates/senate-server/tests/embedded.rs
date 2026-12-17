//! The server started embedded, with no listener, admits and refuses what
//! the HTTP API does for the same input, over a fresh `MemoryStore` and a
//! SQLite log in a temporary directory. Both transports run one table of
//! cases; the HTTP half runs with the `http` feature only.
#![allow(clippy::unwrap_used)]

#[cfg(feature = "http")]
#[path = "support/common.rs"]
mod common;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use senate_core::api::{EventsQuery, StreamQuery};
use senate_core::roster::PrincipalKind;
use senate_core::{
    Address, CommitteeId, CommitteeVisibility, Event, EventId, Kind, Name, NewEvent, Principal,
    RosterConfig, SeatedAgent, SenatorName, Seq,
};
use senate_log::{LogStore, MemoryStore, SqliteStore};
use senate_server::{
    ApiFailure, Authenticate, Credentials, Embedded, Frame, Server, ServerConfig, Subscription,
};

const ALICE: &str = "embedded-alice-token";
const BOB: &str = "embedded-bob-token";
const DAVE: &str = "embedded-dave-token";
const SERVICE: &str = "embedded-service-token";
const WAIT: Duration = Duration::from_secs(5);

fn name(handle: &str) -> Name {
    Name::new(handle).unwrap()
}

fn senator(handle: &str) -> Address {
    Address::Senator(handle.parse::<SenatorName>().unwrap())
}

fn open() -> CommitteeId {
    CommitteeId::new("refund-v2").unwrap()
}

/// Alice's private committee.
fn stealth() -> CommitteeId {
    CommitteeId::new("stealth").unwrap()
}

/// Bearer tokens that can be revoked while the server runs.
struct Directory {
    revoked: Mutex<BTreeSet<&'static str>>,
}

impl Directory {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            revoked: Mutex::new(BTreeSet::new()),
        })
    }

    fn revoke(&self, token: &'static str) {
        self.revoked.lock().unwrap().insert(token);
    }
}

#[async_trait::async_trait]
impl Authenticate for Directory {
    async fn authenticate(&self, token: &str) -> Option<Name> {
        if self.revoked.lock().unwrap().contains(token) {
            return None;
        }
        Some(match token {
            ALICE => name("alice"),
            BOB => name("bob"),
            DAVE => name("dave"),
            SERVICE => name("ci"),
            _ => return None,
        })
    }
}

/// Alice, Bob and Dave are people, `ci` a service; Bob runs `codex`.
fn config() -> ServerConfig {
    let roster = RosterConfig {
        speaker: None,
        secretaries: Default::default(),
        execution_proxies: Default::default(),
        principals: vec![
            Principal::new(name("alice")),
            Principal::new(name("bob")),
            Principal::new(name("dave")),
            Principal::of_kind(name("ci"), PrincipalKind::Service),
        ],
        agents: vec![SeatedAgent::new("codex".parse().unwrap(), name("bob"))],
    };
    // The verifier below replaces the configured tokens.
    ServerConfig::new(roster, Vec::new())
}

/// A log holding Alice's private committee, as a visibility change writes it.
async fn seeded(store: Arc<dyn LogStore>) -> Arc<dyn LogStore> {
    let private = CommitteeVisibility {
        private: true,
        owner: Some(name("alice")),
        members: vec![name("alice")],
        by: name("alice"),
    };
    store
        .append(private.event(
            stealth(),
            EventId::derived(0, "embedded-test:stealth:private"),
            "private".into(),
        ))
        .await
        .unwrap();
    store
}

async fn memory() -> Arc<dyn LogStore> {
    seeded(Arc::new(MemoryStore::new())).await
}

async fn sqlite(dir: &tempfile::TempDir, file: &str) -> Arc<dyn LogStore> {
    seeded(Arc::new(
        SqliteStore::open(&dir.path().join(file)).await.unwrap(),
    ))
    .await
}

async fn start_embedded(store: Arc<dyn LogStore>, auth: Arc<Directory>) -> Embedded {
    Server::builder(config(), store)
        .auth(auth)
        .start_embedded()
        .await
        .unwrap()
}

#[cfg(feature = "http")]
async fn start_http(store: Arc<dyn LogStore>, auth: Arc<Directory>) -> common::TestServer {
    let running = Server::builder(config(), store)
        .auth(auth)
        .start()
        .await
        .unwrap();
    common::TestServer {
        running,
        client: reqwest::Client::new(),
    }
}

fn note(committee: CommitteeId, from: &str, body: &str) -> NewEvent {
    NewEvent::new(committee, Kind::Note, senator(from), body)
}

/// One call of the table.
#[derive(Clone)]
enum Op {
    Me,
    Events(CommitteeId),
    Append(Box<NewEvent>),
}

impl Op {
    fn append(event: NewEvent) -> Self {
        Self::Append(Box::new(event))
    }
}

enum Step {
    Call {
        what: &'static str,
        token: &'static str,
        caller: Option<CommitteeId>,
        op: Op,
        /// `None`: admitted. Else the refusal's status and code.
        refused: Option<(u16, &'static str)>,
    },
    Revoke(&'static str),
}

fn call(
    what: &'static str,
    token: &'static str,
    op: Op,
    refused: Option<(u16, &'static str)>,
) -> Step {
    Step::Call {
        what,
        token,
        caller: None,
        op,
        refused,
    }
}

/// The same inputs for both transports. Event ids are fixed here, so both
/// logs hold the same events.
fn table() -> Vec<Step> {
    let request = NewEvent::new(open(), Kind::Request, senator("ci"), "deploy it");
    vec![
        call(
            "a person writes as themselves",
            ALICE,
            Op::append(note(open(), "alice", "hello")),
            None,
        ),
        call(
            "a person writes as another person's agent",
            ALICE,
            Op::append(note(open(), "codex", "not mine")),
            Some((403, "forbidden")),
        ),
        call(
            "a person writes as their own agent",
            BOB,
            Op::append(note(open(), "codex", "mine")),
            None,
        ),
        call(
            "a person writes as another person",
            BOB,
            Op::append(note(open(), "alice", "forged")),
            Some((403, "forbidden")),
        ),
        call(
            "a service writes a request",
            SERVICE,
            Op::append(request),
            Some((403, "forbidden")),
        ),
        call(
            "a service writes a note",
            SERVICE,
            Op::append(note(open(), "ci", "build green")),
            None,
        ),
        call(
            "the owner writes to her private committee",
            ALICE,
            Op::append(note(stealth(), "alice", "just us")),
            None,
        ),
        call(
            "the owner reads her private committee",
            ALICE,
            Op::Events(stealth()),
            None,
        ),
        call(
            "a non-member reads a private committee",
            BOB,
            Op::Events(stealth()),
            Some((404, "not_found")),
        ),
        call(
            "a non-member writes to a private committee",
            BOB,
            Op::append(note(stealth(), "bob", "let me in")),
            Some((404, "not_found")),
        ),
        Step::Call {
            what: "the owner reads her private committee from another committee",
            token: ALICE,
            caller: Some(open()),
            op: Op::Events(stealth()),
            refused: Some((404, "not_found")),
        },
        call(
            "a person reads the open committee",
            BOB,
            Op::Events(open()),
            None,
        ),
        call("who am I", BOB, Op::Me, None),
        call(
            "an unknown bearer",
            "nobody-token",
            Op::Me,
            Some((401, "unauthorized")),
        ),
        call(
            "an empty bearer",
            "",
            Op::Events(open()),
            Some((401, "unauthorized")),
        ),
        call(
            "a bearer before revocation",
            DAVE,
            Op::append(note(open(), "dave", "still here")),
            None,
        ),
        Step::Revoke(DAVE),
        call(
            "a revoked bearer writes",
            DAVE,
            Op::append(note(open(), "dave", "gone")),
            Some((401, "unauthorized")),
        ),
        call(
            "a revoked bearer reads",
            DAVE,
            Op::Me,
            Some((401, "unauthorized")),
        ),
    ]
}

/// What a call came to, with what differs between two fresh logs (the
/// time an event was written, the log's epoch) left out.
#[derive(Debug, PartialEq)]
enum Outcome {
    Admitted(serde_json::Value),
    Refused {
        status: u16,
        code: String,
        message: String,
    },
}

impl Outcome {
    fn of<T: serde::Serialize>(result: Result<T, ApiFailure>) -> Self {
        match result {
            Ok(value) => Self::Admitted(comparable(serde_json::to_value(value).unwrap())),
            Err(failure) => Self::Refused {
                status: failure.status(),
                code: failure.code().to_owned(),
                message: failure.message().to_owned(),
            },
        }
    }
}

fn comparable(mut value: serde_json::Value) -> serde_json::Value {
    fn strip(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(map) => {
                map.remove("ts");
                map.remove("epoch");
                map.values_mut().for_each(strip);
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    strip(&mut value);
    value
}

trait Transport {
    async fn run(&self, token: &str, caller: Option<&CommitteeId>, op: Op) -> Outcome;
}

impl Transport for Embedded {
    async fn run(&self, token: &str, caller: Option<&CommitteeId>, op: Op) -> Outcome {
        let mut who = Credentials::bearer(token);
        if let Some(caller) = caller {
            who = who.from_committee(caller.clone());
        }
        let client = self.client();
        match op {
            Op::Me => Outcome::of(client.me(&who).await),
            Op::Events(committee) => Outcome::of(
                client
                    .events(&who, &committee, EventsQuery::default())
                    .await,
            ),
            Op::Append(event) => Outcome::of(client.append(&who, *event).await),
        }
    }
}

#[cfg(feature = "http")]
impl Transport for common::TestServer {
    async fn run(&self, token: &str, caller: Option<&CommitteeId>, op: Op) -> Outcome {
        use reqwest::Method;
        let request = match &op {
            Op::Me => self.request(Method::GET, "/v1/me", token),
            Op::Events(committee) => self.request(
                Method::GET,
                &senate_core::api::events_path(committee),
                token,
            ),
            // The path names the body's committee, as the embedded call does.
            Op::Append(event) => self
                .request(
                    Method::POST,
                    &senate_core::api::events_path(&event.committee),
                    token,
                )
                .json(event),
        };
        let request = match caller {
            Some(caller) => {
                request.header(senate_core::api::CALLER_COMMITTEE_HEADER, caller.as_str())
            }
            None => request,
        };
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        if response.status().is_success() {
            Outcome::Admitted(comparable(response.json().await.unwrap()))
        } else {
            let error: senate_core::api::ApiError = response.json().await.unwrap();
            Outcome::Refused {
                status,
                code: error.code,
                message: error.message,
            }
        }
    }
}

/// Run the table, checking each outcome against what it should be.
async fn run_table(
    transport: &impl Transport,
    auth: &Directory,
    steps: &[Step],
) -> Vec<(&'static str, Outcome)> {
    let mut outcomes = Vec::new();
    for step in steps {
        match step {
            Step::Revoke(token) => auth.revoke(token),
            &Step::Call {
                what,
                token,
                ref caller,
                ref op,
                refused,
            } => {
                let outcome = transport.run(token, caller.as_ref(), op.clone()).await;
                match (refused, &outcome) {
                    (None, Outcome::Admitted(_)) => {}
                    (
                        Some((status, code)),
                        Outcome::Refused {
                            status: s, code: c, ..
                        },
                    ) if *s == status && c == code => {}
                    _ => panic!("{what}: expected {refused:?}, got {outcome:?}"),
                }
                outcomes.push((what, outcome));
            }
        }
    }
    outcomes
}

async fn embedded_table(store: Arc<dyn LogStore>, steps: &[Step]) -> Vec<(&'static str, Outcome)> {
    let auth = Directory::new();
    let senate = start_embedded(store, auth.clone()).await;
    let outcomes = run_table(&senate, &auth, steps).await;
    senate.shutdown().await.unwrap();
    outcomes
}

#[cfg(feature = "http")]
async fn http_table(store: Arc<dyn LogStore>, steps: &[Step]) -> Vec<(&'static str, Outcome)> {
    let auth = Directory::new();
    let server = start_http(store, auth.clone()).await;
    let outcomes = run_table(&server, &auth, steps).await;
    server.running.shutdown().await.unwrap();
    outcomes
}

#[tokio::test]
async fn embedded_and_http_admit_and_refuse_alike_in_memory() {
    let steps = table();
    let embedded = embedded_table(memory().await, &steps).await;
    #[cfg(feature = "http")]
    assert_eq!(embedded, http_table(memory().await, &steps).await);
    #[cfg(not(feature = "http"))]
    let _ = embedded;
}

#[tokio::test]
async fn embedded_and_http_admit_and_refuse_alike_over_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let steps = table();
    let embedded = embedded_table(sqlite(&dir, "embedded.db").await, &steps).await;
    #[cfg(feature = "http")]
    assert_eq!(
        embedded,
        http_table(sqlite(&dir, "http.db").await, &steps).await
    );
    #[cfg(not(feature = "http"))]
    let _ = embedded;
}

/// One SQLite log, written embedded, read back through either transport
/// after a restart: the same page, byte for byte. Each start also shows the
/// previous shutdown released the log's engine lease.
#[tokio::test]
async fn a_sqlite_log_reads_the_same_after_an_embedded_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("log.db");
    let alice = Credentials::bearer(ALICE);
    let auth = Directory::new();
    let first = start_embedded(sqlite(&dir, "log.db").await, auth.clone()).await;
    run_table(&first, &auth, &table()).await;
    let written = first
        .client()
        .events(&alice, &open(), EventsQuery::default())
        .await
        .unwrap();
    let bodies: Vec<&str> = written.events.iter().map(|e| e.body.as_str()).collect();
    assert_eq!(bodies, ["hello", "mine", "build green", "still here"]);
    first.shutdown().await.unwrap();

    let reopened: Arc<dyn LogStore> = Arc::new(SqliteStore::open(&db).await.unwrap());
    let again = start_embedded(reopened, Directory::new()).await;
    let read = again
        .client()
        .events(&alice, &open(), EventsQuery::default())
        .await
        .unwrap();
    assert_eq!(read, written);
    again.shutdown().await.unwrap();

    #[cfg(feature = "http")]
    {
        let reopened: Arc<dyn LogStore> = Arc::new(SqliteStore::open(&db).await.unwrap());
        let server = start_http(reopened, Directory::new()).await;
        let response = server
            .request(
                reqwest::Method::GET,
                &senate_core::api::events_path(&open()),
                ALICE,
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let page: senate_core::api::EventsPage = response.json().await.unwrap();
        assert_eq!(page, written);
        server.running.shutdown().await.unwrap();
    }
}

/// What a stream said, without pings.
#[derive(Debug, PartialEq)]
enum Said {
    Office(Option<senate_core::Office>),
    Event(Seq, String),
}

fn said(frame: Frame) -> Option<Said> {
    match frame {
        Frame::Office(office) => Some(Said::Office(office)),
        Frame::Event(event) => Some(Said::Event(event.seq, event.body.clone())),
        Frame::Ping(_) => None,
        other => panic!("unexpected frame {other:?}"),
    }
}

async fn next_said(stream: &mut Subscription) -> Option<Said> {
    loop {
        let frame = tokio::time::timeout(WAIT, stream.next())
            .await
            .expect("timed out waiting for a frame")?;
        if let Some(said) = said(frame) {
            return Some(said);
        }
    }
}

/// Alice follows the open committee; Bob writes; Alice's bearer is revoked;
/// Bob writes again. The stream says the office, then Bob's first note,
/// then ends before the second.
async fn embedded_stream(store: Arc<dyn LogStore>) -> Vec<Said> {
    let auth = Directory::new();
    let senate = start_embedded(store, auth.clone()).await;
    let client = senate.client();
    let bob = Credentials::bearer(BOB);
    let head: Event = client
        .append(&bob, note(open(), "bob", "before"))
        .await
        .unwrap()
        .event;
    let query = StreamQuery {
        after: head.seq,
        senator: None,
    };
    let mut stream = client
        .subscribe(&Credentials::bearer(ALICE), &open(), query, false)
        .await
        .unwrap();
    let mut seen = vec![next_said(&mut stream).await.unwrap()];
    client
        .append(&bob, note(open(), "bob", "first"))
        .await
        .unwrap();
    seen.push(next_said(&mut stream).await.unwrap());
    auth.revoke(ALICE);
    client
        .append(&bob, note(open(), "bob", "second"))
        .await
        .unwrap();
    assert_eq!(next_said(&mut stream).await, None, "the stream ends");
    drop(stream);
    senate.shutdown().await.unwrap();
    seen
}

#[cfg(feature = "http")]
async fn http_stream(store: Arc<dyn LogStore>) -> Vec<Said> {
    let auth = Directory::new();
    let server = start_http(store, auth.clone()).await;
    let post = |text: &'static str| {
        let event = note(open(), "bob", text);
        let server = &server;
        async move {
            let response = server.post_event(BOB, &event).await;
            assert!(response.status().is_success());
            response
                .json::<senate_core::api::AppendResponse>()
                .await
                .unwrap()
                .event
        }
    };
    let head = post("before").await;
    let mut stream = server.stream(ALICE, Some(head.seq.0), None).await;
    let mut next = async || {
        loop {
            match stream.frame().await? {
                common::Frame::Office(office) => return Some(Said::Office(office)),
                common::Frame::Event(event) => return Some(Said::Event(event.seq, event.body)),
                common::Frame::Ping(_) => continue,
            }
        }
    };
    let mut seen = vec![next().await.unwrap()];
    post("first").await;
    seen.push(next().await.unwrap());
    auth.revoke(ALICE);
    post("second").await;
    assert_eq!(next().await, None, "the stream ends");
    server.running.shutdown().await.unwrap();
    seen
}

#[tokio::test]
async fn a_subscription_delivers_then_ends_when_the_bearer_is_revoked() {
    let dir = tempfile::tempdir().unwrap();
    // `before` is the committee's first event, so `first` is its second.
    let expected = vec![Said::Office(None), Said::Event(Seq(2), "first".into())];
    assert_eq!(embedded_stream(memory().await).await, expected);
    assert_eq!(
        embedded_stream(sqlite(&dir, "embedded.db").await).await,
        expected
    );
    #[cfg(feature = "http")]
    {
        assert_eq!(http_stream(memory().await).await, expected);
        assert_eq!(http_stream(sqlite(&dir, "http.db").await).await, expected);
    }
}

/// The embedded start binds nothing: it succeeds while the configured
/// listen address is held, where a listening start cannot.
#[tokio::test]
async fn an_embedded_start_binds_no_listener() {
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = held.local_addr().unwrap().to_string();
    let configured = || {
        let mut config = config();
        config.listen = address.clone();
        config
    };
    let senate = Server::builder(configured(), memory().await)
        .auth(Directory::new())
        .start_embedded()
        .await
        .unwrap();
    // Still the test's alone: nothing else accepted on it.
    held.set_nonblocking(true).unwrap();
    assert_eq!(
        held.accept().map(|_| ()).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    senate.shutdown().await.unwrap();
    #[cfg(feature = "http")]
    assert!(matches!(
        Server::builder(configured(), memory().await)
            .auth(Directory::new())
            .start()
            .await,
        Err(senate_server::ServerError::Bind { .. })
    ));
}
