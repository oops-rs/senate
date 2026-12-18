//! The server started embedded, with no listener, admits and refuses what
//! the HTTP API does for the same input, over a fresh `MemoryStore` and a
//! SQLite log in a temporary directory. Both transports run one table of
//! cases; the HTTP half runs with the `http` feature only.
#![allow(clippy::unwrap_used)]

#[cfg(feature = "http")]
#[path = "support/common.rs"]
mod common;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use senate_core::api::{
    EventsQuery, MemoryQuery, ProposalAction, ResolveProposalRequest, StreamQuery, ThreadOperation,
    ThreadsQuery,
};
use senate_core::roster::PrincipalKind;
use senate_core::{
    Address, CommitteeId, CommitteeVisibility, Event, EventId, Kind, Name, NewEvent, Principal,
    ProposalEffect, ProposalPayload, RosterConfig, SeatedAgent, SenatorName, Seq, meta,
};
use senate_log::{LogStore, MemoryStore, SqliteStore};
use sins::engine::{
    ApiFailure, Authenticate, Credentials, Embedded, EmbeddedClient, Frame, Server, ServerConfig,
    Subscription,
};
use tokio::sync::Notify;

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

/// Where Alice hands Bob's agent work: its first event is her request.
fn tasks() -> CommitteeId {
    CommitteeId::new("tasks").unwrap()
}

/// Where Bob's agent proposes: its first event is the proposal.
fn governed() -> CommitteeId {
    CommitteeId::new("governed").unwrap()
}

/// Bearer tokens that can be revoked while the server runs. It counts the
/// checks, and holds the one [`Directory::hold`] names.
struct Directory {
    revoked: Mutex<BTreeSet<&'static str>>,
    checks: AtomicUsize,
    /// The check to hold, counted from 1 over the directory's life.
    hold: Mutex<Option<(usize, Arc<Hold>)>>,
}

/// A check held: `entered` once it waits, until `resume`.
#[derive(Default)]
struct Hold {
    entered: Notify,
    resume: Notify,
}

impl Directory {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            revoked: Mutex::new(BTreeSet::new()),
            checks: AtomicUsize::new(0),
            hold: Mutex::new(None),
        })
    }

    /// Hold the `nth` check from now on (1 is the next).
    fn hold(&self, nth: usize) -> Arc<Hold> {
        let hold = Arc::new(Hold::default());
        let at = self.checks.load(Ordering::SeqCst) + nth;
        *self.hold.lock().unwrap() = Some((at, hold.clone()));
        hold
    }

    fn revoke(&self, token: &'static str) {
        self.revoked.lock().unwrap().insert(token);
    }
}

#[async_trait::async_trait]
impl Authenticate for Directory {
    async fn authenticate(&self, token: &str) -> Option<Name> {
        let this = self.checks.fetch_add(1, Ordering::SeqCst) + 1;
        let hold = {
            let mut held = self.hold.lock().unwrap();
            match held.take() {
                Some((at, hold)) if at == this => Some(hold),
                other => {
                    *held = other;
                    None
                }
            }
        };
        if let Some(hold) = hold {
            hold.entered.notify_one();
            hold.resume.notified().await;
        }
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
    let running = senate_server::Server::builder(config().into(), store)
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
    Threads(CommitteeId),
    Memory(CommitteeId),
    /// Approve the proposal at the root of a committee at a revision.
    Approve(CommitteeId, Seq, EventId),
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
    let hello = note(open(), "alice", "hello");
    let work = NewEvent::new(tasks(), Kind::Request, senator("alice"), "rotate the keys")
        .to(senator("codex"));
    let decide = |by: &str, refuse: bool| {
        Op::append(ThreadOperation::Authorize { refuse }.append_command(
            tasks(),
            senator(by),
            Seq(1),
            EventId::new(),
        ))
    };
    let authorize = decide("bob", false);
    let proposal = NewEvent::new(governed(), Kind::Note, senator("codex"), "why").with_meta(
        meta::PROPOSAL,
        ProposalPayload {
            v: 1,
            title: "Rotate monthly".into(),
            resolution: "Keys rotate every 30 days.".into(),
            effect: ProposalEffect::Decision,
            origin_order: None,
            origin_order_rev: None,
            matters: Vec::new(),
            supersedes: None,
        }
        .value(),
    );
    let approve = Op::Approve(governed(), Seq(1), proposal.id.clone());
    vec![
        call(
            "a person writes as themselves",
            ALICE,
            Op::append(hello.clone()),
            None,
        ),
        call("the same append, retried", ALICE, Op::append(hello), None),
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
            "a person hands an agent work",
            ALICE,
            Op::append(work),
            None,
        ),
        call(
            "an agent authorizes work",
            BOB,
            decide("codex", false),
            Some((403, "forbidden")),
        ),
        call(
            "a service authorizes work",
            SERVICE,
            decide("ci", false),
            Some((403, "forbidden")),
        ),
        call("a person authorizes work", BOB, authorize.clone(), None),
        call("the same authorization, retried", BOB, authorize, None),
        call(
            "the opposite decision",
            ALICE,
            decide("alice", true),
            Some((409, "conflict")),
        ),
        call(
            "a person reads the task board",
            ALICE,
            Op::Threads(tasks()),
            None,
        ),
        call(
            "a non-member reads a private committee's board",
            BOB,
            Op::Threads(stealth()),
            Some((404, "not_found")),
        ),
        call(
            "the owner reads her private committee's memory",
            ALICE,
            Op::Memory(stealth()),
            None,
        ),
        call(
            "a non-member reads a private committee's memory",
            BOB,
            Op::Memory(stealth()),
            Some((404, "not_found")),
        ),
        call("an agent proposes", BOB, Op::append(proposal), None),
        call(
            "a service resolves a proposal",
            SERVICE,
            approve.clone(),
            Some((403, "forbidden")),
        ),
        call(
            "a person resolves a stale revision",
            ALICE,
            Op::Approve(governed(), Seq(1), EventId::new()),
            Some((409, "conflict")),
        ),
        call("a person approves a proposal", ALICE, approve.clone(), None),
        call(
            "a proposal approved again",
            ALICE,
            approve,
            Some((409, "conflict")),
        ),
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
        call(
            "a revoked bearer reads the task board",
            DAVE,
            Op::Threads(tasks()),
            Some((401, "unauthorized")),
        ),
        call(
            "a revoked bearer resolves",
            DAVE,
            Op::Approve(governed(), Seq(1), EventId::new()),
            Some((401, "unauthorized")),
        ),
    ]
}

/// What a call came to, with what differs between two fresh logs (when
/// something was written, the log's epoch, and the id the server gives
/// an execution decision) left out.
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
                // The server picks an execution decision's id at random.
                let decision = map.get("meta").is_some_and(|meta| {
                    meta.get(meta::EXECUTION_AUTH).is_some()
                        || meta.get(meta::EXECUTION_REFUSED).is_some()
                });
                map.retain(|key, _| {
                    !(key == "ts"
                        || key == "epoch"
                        || key.ends_with("_ts")
                        || key.ends_with("_at")
                        || decision && key == "id")
                });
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
            Op::Threads(committee) => Outcome::of(
                client
                    .threads(&who, &committee, ThreadsQuery::default())
                    .await,
            ),
            Op::Memory(committee) => Outcome::of(
                client
                    .memory(&who, &committee, MemoryQuery::default())
                    .await,
            ),
            Op::Approve(committee, root, revision) => Outcome::of(
                client
                    .resolve_proposal(&who, &committee, root, approval(revision))
                    .await,
            ),
        }
    }
}

fn approval(revision: EventId) -> ResolveProposalRequest {
    ResolveProposalRequest {
        action: ProposalAction::Approve,
        expected_revision: revision,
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
            Op::Threads(committee) => self.request(
                Method::GET,
                &senate_core::api::threads_path(committee),
                token,
            ),
            Op::Memory(committee) => self.request(
                Method::GET,
                &senate_core::api::memory_path(committee),
                token,
            ),
            Op::Approve(committee, root, revision) => self
                .request(
                    Method::POST,
                    &format!("/v1/committees/{committee}/proposals/{root}/resolve"),
                    token,
                )
                .json(&approval(revision.clone())),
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

/// The two transports' outcomes, row by row, so a difference names its row.
#[cfg(feature = "http")]
fn alike(embedded: &[(&'static str, Outcome)], http: &[(&'static str, Outcome)]) {
    assert_eq!(embedded.len(), http.len());
    for (embedded, http) in embedded.iter().zip(http) {
        // Me.version names the package that serves the request, not the protocol.
        if let (("who am I", Outcome::Admitted(a)), ("who am I", Outcome::Admitted(b))) =
            (embedded, http)
        {
            assert_eq!(a["version"], sins::VERSION);
            assert_eq!(b["version"], env!("CARGO_PKG_VERSION"));
            let mut expected = b.clone();
            expected["version"] = a["version"].clone();
            assert_eq!(a, &expected);
        } else {
            assert_eq!(embedded, http);
        }
    }
}

#[tokio::test]
async fn embedded_and_http_admit_and_refuse_alike_in_memory() {
    let steps = table();
    let embedded = embedded_table(memory().await, &steps).await;
    #[cfg(feature = "http")]
    alike(&embedded, &http_table(memory().await, &steps).await);
    #[cfg(not(feature = "http"))]
    let _ = embedded;
}

#[tokio::test]
async fn embedded_and_http_admit_and_refuse_alike_over_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let steps = table();
    let embedded = embedded_table(sqlite(&dir, "embedded.db").await, &steps).await;
    #[cfg(feature = "http")]
    alike(
        &embedded,
        &http_table(sqlite(&dir, "http.db").await, &steps).await,
    );
    #[cfg(not(feature = "http"))]
    let _ = embedded;
}

/// One SQLite log, written embedded, read back through either transport
/// after a restart: the same page and task board, byte for byte. Each start also shows the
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

    let board = first
        .client()
        .threads(&alice, &tasks(), ThreadsQuery::default())
        .await
        .unwrap();
    assert_eq!(board.threads.len(), 1);
    first.shutdown().await.unwrap();

    let reopened: Arc<dyn LogStore> = Arc::new(SqliteStore::open(&db).await.unwrap());
    let again = start_embedded(reopened, Directory::new()).await;
    let read = again
        .client()
        .events(&alice, &open(), EventsQuery::default())
        .await
        .unwrap();
    assert_eq!(read, written);
    let replayed = again
        .client()
        .threads(&alice, &tasks(), ThreadsQuery::default())
        .await
        .unwrap();
    assert_eq!(replayed, board);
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
        let response = server
            .request(
                reqwest::Method::GET,
                &senate_core::api::threads_path(&tasks()),
                ALICE,
            )
            .send()
            .await
            .unwrap();
        let page: senate_core::api::ThreadsPage = response.json().await.unwrap();
        assert_eq!(page, board);
        server.running.shutdown().await.unwrap();
    }
}

/// A lost typed response can be recovered over HTTP after restarting the
/// kernel. Rebuild the wire request independently of the typed conversion.
#[cfg(feature = "http")]
#[tokio::test]
async fn typed_request_retries_over_http_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let embedded = start_embedded(sqlite(&dir, "tasks.db").await, Directory::new()).await;
    let id = EventId::new();
    let task = sins::engine::procedure::RequestTask {
        id: id.clone(),
        committee: tasks(),
        from: senator("alice"),
        to: senator("codex"),
        body: "review patch".into(),
    };
    let first = embedded
        .client()
        .invoke(&Credentials::bearer(ALICE), task)
        .await
        .unwrap();
    assert!(!first.duplicate);
    embedded.shutdown().await.unwrap();

    let store = SqliteStore::open(&dir.path().join("tasks.db"))
        .await
        .unwrap();
    let server = start_http(Arc::new(store), Directory::new()).await;
    let mut event = NewEvent::new(tasks(), Kind::Request, senator("alice"), "review patch")
        .to(senator("codex"))
        .with_id(id);
    let retry: senate_core::api::AppendResponse = server
        .post_event(ALICE, &event)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(retry.duplicate);
    assert_eq!(retry.event, first.event);

    event.body = "different request".into();
    assert_eq!(
        server.post_event(ALICE, &event).await.status(),
        reqwest::StatusCode::CONFLICT
    );
    server.running.shutdown().await.unwrap();
}

/// The Speaker is the requested office. Both transports persist the service
/// identity, even when the first receipt is lost across a restart.
#[cfg(feature = "http")]
#[tokio::test]
async fn service_speaker_retries_http_dispatch_through_embedded() {
    use sins::{
        engine::ServiceSpeakerPolicy,
        procedure::{RequestTask, SendHeartbeat},
    };
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config();
    cfg.roster.speaker = Some("senator::ci".parse().unwrap());
    let policy = ServiceSpeakerPolicy::new(name("ci"), [(open(), "codex".parse().unwrap())]);
    let running =
        senate_server::Server::builder(cfg.clone().into(), sqlite(&dir, "office.db").await)
            .service_speaker(policy.clone())
            .auth(Directory::new())
            .start()
            .await
            .unwrap();
    let http = common::TestServer {
        running,
        client: reqwest::Client::new(),
    };
    http.heartbeat(BOB, "codex")
        .await
        .error_for_status()
        .unwrap();
    http.request(
        reqwest::Method::PUT,
        &senate_core::api::chair_path(&open()),
        BOB,
    )
    .json(&serde_json::json!({"senator":"codex"}))
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap();
    let event =
        NewEvent::new(open(), Kind::Request, Address::Speaker, "verify issue").to(senator("codex"));
    let first: senate_core::api::AppendResponse = http
        .post_event(SERVICE, &event)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!first.duplicate);
    assert_eq!(first.event.from, senator("ci"));
    assert_eq!(first.event.meta[meta::ACTED_BY], "ci");
    assert!(!first.event.meta.contains_key(meta::EXECUTION_AUTH));
    http.running.shutdown().await.unwrap();

    let store = SqliteStore::open(&dir.path().join("office.db"))
        .await
        .unwrap();
    let kernel = Server::builder(cfg, Arc::new(store))
        .service_speaker(policy)
        .auth(Directory::new())
        .start_embedded()
        .await
        .unwrap();
    let client = kernel.client();
    client
        .invoke(
            &Credentials::bearer(BOB),
            SendHeartbeat(
                open(),
                senate_core::api::Heartbeat {
                    agent: "codex".parse().unwrap(),
                    dir: None,
                    branch: None,
                    hosted: None,
                    paused: false,
                    left: false,
                    sessions: 1,
                    cursor: Seq::ZERO,
                },
            ),
        )
        .await
        .unwrap();
    let retry = client
        .invoke(
            &Credentials::bearer(SERVICE),
            RequestTask {
                committee: open(),
                id: event.id,
                from: Address::Speaker,
                to: senator("codex"),
                body: event.body,
            },
        )
        .await
        .unwrap();
    assert!(retry.duplicate);
    assert_eq!(retry.event, first.event);
    kernel.shutdown().await.unwrap();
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

/// A log where Bob seats `codex` in the open committee, `codex` speaks, Bob
/// unseats it and writes after; when `rejoined`, Bob seats it again and it
/// speaks once more.
async fn with_an_unseating(store: Arc<dyn LogStore>, rejoined: bool) -> Arc<dyn LogStore> {
    use senate_core::CommitteeSeatAction::{Join, Unseat};
    let change = |action, id| {
        senate_core::CommitteeSeatChange {
            senator: "codex".parse().unwrap(),
            action,
            by: name("bob"),
        }
        .event(open(), EventId::derived(0, id))
    };
    let mut events = vec![
        change(Join, "embedded-test:codex:join"),
        note(open(), "codex", "seated"),
        change(Unseat, "embedded-test:codex:unseat"),
        note(open(), "bob", "after the unseating"),
    ];
    if rejoined {
        events.push(change(Join, "embedded-test:codex:rejoin"));
        events.push(note(open(), "codex", "back"));
    }
    for event in events {
        store.append(event).await.unwrap();
    }
    store
}

/// What a stream as `codex` from the start said up to `codex`'s last note,
/// or its refusal.
type Unseated = Result<Vec<Said>, (u16, String, String)>;

fn last(said: &Said) -> bool {
    matches!(said, Said::Event(_, body) if body == "back")
}

async fn embedded_unseated(store: Arc<dyn LogStore>) -> Unseated {
    let senate = start_embedded(store, Directory::new()).await;
    let query = StreamQuery {
        after: Seq(0),
        senator: Some("codex".parse().unwrap()),
    };
    let subscribed = senate
        .client()
        .subscribe(&Credentials::bearer(BOB), &open(), query, false)
        .await;
    let result = match subscribed {
        Ok(mut stream) => {
            let mut seen = Vec::new();
            while let Some(said) = next_said(&mut stream).await {
                let done = last(&said);
                seen.push(said);
                if done {
                    break;
                }
            }
            Ok(seen)
        }
        Err(refused) => Err((
            refused.status(),
            refused.code().to_owned(),
            refused.message().to_owned(),
        )),
    };
    senate.shutdown().await.unwrap();
    result
}

#[cfg(feature = "http")]
async fn http_unseated(store: Arc<dyn LogStore>) -> Unseated {
    let server = start_http(store, Directory::new()).await;
    let response = server.try_stream(BOB, Some("codex"), Some(0), None).await;
    let result = if response.status().is_success() {
        let mut stream = common::Sse(Box::pin(eventsource_stream::Eventsource::eventsource(
            response.bytes_stream(),
        )));
        let mut seen = Vec::new();
        while let Some(frame) = tokio::time::timeout(WAIT, stream.frame())
            .await
            .expect("timed out waiting for a frame")
        {
            let said = match frame {
                common::Frame::Office(office) => Said::Office(office),
                common::Frame::Event(event) => Said::Event(event.seq, event.body),
                common::Frame::Ping(_) => continue,
            };
            let done = last(&said);
            seen.push(said);
            if done {
                break;
            }
        }
        Ok(seen)
    } else {
        let status = response.status().as_u16();
        let body: senate_core::api::ApiError = response.json().await.unwrap();
        Err((status, body.code, body.message))
    };
    server.running.shutdown().await.unwrap();
    result
}

/// A named stream for an agent unseated in the log is refused at open; one
/// for an agent seated again reads the earlier unseating as history. Both
/// transports agree, over memory and SQLite.
#[tokio::test]
async fn a_named_subscription_follows_its_agents_unseating() {
    let dir = tempfile::tempdir().unwrap();
    let refused: Unseated = Err((
        400,
        "bad_request".into(),
        "codex must explicitly join refund-v2 before connecting".into(),
    ));
    let rejoined: Unseated = Ok(vec![
        Said::Office(None),
        Said::Event(Seq(1), String::new()),
        Said::Event(Seq(2), "seated".into()),
        Said::Event(Seq(3), String::new()),
        Said::Event(Seq(4), "after the unseating".into()),
        Said::Event(Seq(5), String::new()),
        Said::Event(Seq(6), "back".into()),
    ]);
    for (again, expected) in [(false, refused), (true, rejoined)] {
        let file = |transport: &str| format!("{transport}-{again}.db");
        assert_eq!(
            embedded_unseated(with_an_unseating(memory().await, again).await).await,
            expected
        );
        assert_eq!(
            embedded_unseated(
                with_an_unseating(sqlite(&dir, &file("embedded")).await, again).await
            )
            .await,
            expected
        );
        #[cfg(feature = "http")]
        {
            assert_eq!(
                http_unseated(with_an_unseating(memory().await, again).await).await,
                expected
            );
            assert_eq!(
                http_unseated(with_an_unseating(sqlite(&dir, &file("http")).await, again).await)
                    .await,
                expected
            );
        }
    }
}

/// The kernel has no listener setting. The host owns its socket.
#[tokio::test]
async fn an_embedded_start_binds_no_listener() {
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let senate = Server::builder(config(), memory().await)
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
        senate_server::Server::builder(
            {
                let mut config = senate_server::ServerConfig::from(config());
                config.listen = held.local_addr().unwrap().to_string();
                config
            },
            memory().await
        )
        .auth(Directory::new())
        .start()
        .await,
        Err(senate_server::ServerError::Bind { .. })
    ));
}

/// A committee nobody has written to.
fn quiet() -> CommitteeId {
    CommitteeId::new("quiet").unwrap()
}

/// Everything the log keeps: each committee's events, and the registry.
async fn kept(store: &dyn LogStore) -> (Vec<Event>, Vec<(String, serde_json::Value)>) {
    let mut events = Vec::new();
    for committee in store.committees().await.unwrap() {
        events.extend(store.read(&committee, Seq(0), usize::MAX).await.unwrap());
    }
    (events, store.registry("").await.unwrap())
}

/// `scout` is nobody's yet: Bob writing as it would seat it for him.
fn first_contact() -> NewEvent {
    note(quiet(), "scout", "first contact")
}

/// Every call of a client kept past the server's stop is refused before its
/// bearer is checked.
async fn refused_after_the_stop(client: &EmbeddedClient, auth: &Directory) {
    let bob = Credentials::bearer(BOB);
    let checks = auth.checks.load(Ordering::SeqCst);
    let stopped = |failure: ApiFailure| {
        assert_eq!((failure.status(), failure.code()), (503, "internal"));
    };
    stopped(client.identify(&bob).await.unwrap_err());
    stopped(client.me(&bob).await.unwrap_err());
    stopped(
        client
            .events(&bob, &quiet(), EventsQuery::default())
            .await
            .unwrap_err(),
    );
    stopped(client.append(&bob, first_contact()).await.unwrap_err());
    stopped(
        client
            .threads(&bob, &quiet(), ThreadsQuery::default())
            .await
            .unwrap_err(),
    );
    stopped(
        client
            .memory(&bob, &quiet(), MemoryQuery::default())
            .await
            .unwrap_err(),
    );
    stopped(
        client
            .resolve_proposal(&bob, &quiet(), Seq(1), approval(EventId::new()))
            .await
            .unwrap_err(),
    );
    let query = StreamQuery {
        after: Seq(0),
        senator: None,
    };
    stopped(
        client
            .subscribe(&bob, &quiet(), query, false)
            .await
            .err()
            .unwrap(),
    );
    assert_eq!(auth.checks.load(Ordering::SeqCst), checks);
}

/// A client and an unread subscription kept past `stop`: the calls are
/// refused, the subscription ends without a frame, and the log keeps
/// nothing new.
async fn kept_past_the_stop(store: Arc<dyn LogStore>, drop_it: bool) {
    let mut before = kept(store.as_ref()).await;
    let auth = Directory::new();
    let senate = start_embedded(store.clone(), auth.clone()).await;
    // A fresh engine reserves its organization ID. No other writes are expected.
    before.1.push((
        "sins:organization:v1".into(),
        serde_json::json!(senate.id()),
    ));
    let client = senate.client();
    let query = StreamQuery {
        after: Seq(0),
        senator: None,
    };
    let mut unread = client
        .subscribe(&Credentials::bearer(BOB), &quiet(), query, false)
        .await
        .unwrap();
    if drop_it {
        drop(senate);
    } else {
        senate.shutdown().await.unwrap();
    }
    assert!(
        tokio::time::timeout(WAIT, unread.next())
            .await
            .unwrap()
            .is_none()
    );
    refused_after_the_stop(&client, &auth).await;
    assert_eq!(kept(store.as_ref()).await, before);
}

#[tokio::test]
async fn a_client_kept_past_shutdown_or_drop_is_refused_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    for drop_it in [false, true] {
        kept_past_the_stop(memory().await, drop_it).await;
        kept_past_the_stop(sqlite(&dir, &format!("kept-{drop_it}.db")).await, drop_it).await;
    }
}

/// A first contact held in a bearer check while the server shuts down
/// finishes that check, then is refused before it seats `scout`: the log
/// keeps nothing new. The first check is the call's own; the second, the
/// registration's admission, after the client's stop checks.
async fn held_across_shutdown(nth: usize) {
    let store = memory().await;
    let mut before = kept(store.as_ref()).await;
    let auth = Directory::new();
    let senate = start_embedded(store.clone(), auth.clone()).await;
    // A fresh engine reserves its organization ID. No other writes are expected.
    before.1.push((
        "sins:organization:v1".into(),
        serde_json::json!(senate.id()),
    ));
    let client = senate.client();
    let hold = auth.hold(nth);
    let call = tokio::spawn(async move {
        client
            .append(&Credentials::bearer(BOB), first_contact())
            .await
    });
    tokio::time::timeout(WAIT, hold.entered.notified())
        .await
        .unwrap();
    senate.shutdown().await.unwrap();
    hold.resume.notify_one();
    let failure = tokio::time::timeout(WAIT, call)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!((failure.status(), failure.code()), (503, "internal"));
    assert_eq!(kept(store.as_ref()).await, before);
}

#[tokio::test]
async fn a_call_held_in_its_bearer_check_across_shutdown_seats_nothing() {
    held_across_shutdown(1).await;
}

#[tokio::test]
async fn a_first_contact_held_in_its_admission_across_shutdown_seats_nothing() {
    held_across_shutdown(2).await;
}

/// A client call's future stays small: the operation is boxed, as an HTTP
/// request's is, so a host awaiting many calls in one task does not carry
/// each one's state (an append's is tens of kilobytes) on its stack.
#[tokio::test]
async fn a_client_call_is_boxed() {
    let senate = start_embedded(memory().await, Directory::new()).await;
    let client = senate.client();
    let bob = Credentials::bearer(BOB);
    let append = client.append(&bob, note(open(), "bob", "small"));
    assert!(
        std::mem::size_of_val(&append) <= 2048,
        "{} bytes",
        std::mem::size_of_val(&append)
    );
    append.await.unwrap();
    senate.shutdown().await.unwrap();
}
