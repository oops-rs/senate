//! The server in process, with no listener.
//!
//! [`ServerBuilder::start_embedded`](crate::ServerBuilder::start_embedded)
//! starts the same supervision tree, writers and schedules as the HTTP
//! server and returns an [`Embedded`] handle. A Rust host calls it through
//! an [`EmbeddedClient`], whose operations are the HTTP routes' own
//! (`crate::ops`): the same checks, in the same order, with the same
//! refusals ([`ApiFailure`]).
//!
//! Every call names its caller with [`Credentials`]: a bearer token, checked
//! by the server's [`Authenticate`](crate::Authenticate) on that very call,
//! and the committee the caller acts from. The bearer is checked again
//! where the committee's writer admits a write, and before each stream
//! frame is released, exactly as for an HTTP request. The handle offers
//! these operations and nothing else: no hub, no unauthenticated path.
//!
//! ```no_run
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! use senate_server::{Credentials, Server, ServerConfig};
//!
//! let config = ServerConfig::load("senate-server.toml".as_ref())?;
//! let store = senate_log::connect(&config.database_url).await?;
//! let senate = Server::builder(config, store).start_embedded().await?;
//! let client = senate.client();
//! let me = client.me(&Credentials::bearer("alice-token")).await?;
//! println!("{} sees {} committees", me.person, me.committees.len());
//! senate.shutdown().await?;
//! # Ok(())
//! # }
//! ```

use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};

use futures::{Stream, StreamExt};
use senate_core::api::{
    AppendResponse, EventsPage, EventsQuery, Me, MemoryQuery, MemoryResults,
    ResolveProposalRequest, ResolveProposalResponse, StreamQuery, ThreadsPage, ThreadsQuery,
};
use senate_core::{CommitteeId, Name, NewEvent, Seq};
use tokio::sync::watch;

use crate::ops::{self, ApiFailure, Context, Frame, Person};
use crate::server::{Core, ServerError};

/// A server started with no listener. Dropping it stops the server without
/// waiting; prefer [`Embedded::shutdown`].
///
/// Either way, every [`EmbeddedClient`] and [`Subscription`] is told first:
/// from then on a call is refused (`503`, code `internal`) before it checks
/// its bearer, and a subscription ends before its next frame. A call
/// already under way finishes or fails, but starts no further effect: no
/// first-contact registration, append or stream presence.
pub struct Embedded {
    // Dropped first: the clients are told before the server stops.
    stop: Stop,
    core: Core,
    client: EmbeddedClient,
}

/// Tells the clients the server is stopping, at the latest when dropped.
struct Stop(watch::Sender<bool>);

impl Stop {
    fn set(&self) {
        self.0.send_replace(true);
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        self.set();
    }
}

impl Embedded {
    pub(crate) fn new(core: Core, mut ops: Context) -> Self {
        let (stop, stopped) = watch::channel(false);
        ops.stopped = Some(stopped);
        Self {
            stop: Stop(stop),
            core,
            client: EmbeddedClient { ops },
        }
    }

    /// A handle for calling the server. Clones share the server, and stop
    /// working when it stops.
    pub fn client(&self) -> EmbeddedClient {
        self.client.clone()
    }

    /// Refuse every client call and end every subscription, then stop the
    /// schedules, the supervision tree and release the log's engine lease:
    /// the HTTP server's shutdown with no listener in front.
    pub async fn shutdown(self) -> Result<(), ServerError> {
        self.stop.set();
        self.core.shutdown().await?;
        tracing::info!("embedded senate server stopped");
        Ok(())
    }
}

/// Who calls: a bearer token naming a person, and the committee the caller
/// acts from, if any (HTTP's `X-Senate-Caller-Committee`).
#[derive(Clone)]
pub struct Credentials {
    token: String,
    caller: Option<CommitteeId>,
}

impl Credentials {
    /// The bare token, as an `Authorization: Bearer <token>` header carries
    /// it.
    pub fn bearer(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            caller: None,
        }
    }

    /// Call from `committee`, as an agent session acting from it does:
    /// private committees stay isolated from agents outside them.
    pub fn from_committee(mut self, committee: CommitteeId) -> Self {
        self.caller = Some(committee);
        self
    }

    /// The token as HTTP reads it: trimmed, and absent when empty.
    fn token(&self) -> Option<&str> {
        let token = self.token.trim();
        (!token.is_empty()).then_some(token)
    }
}

/// Never prints the token.
impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("token", &"<redacted>")
            .field("caller", &self.caller)
            .finish()
    }
}

/// The typed, authenticated operations of an [`Embedded`] server. Each is
/// the HTTP route of the same name without HTTP.
#[derive(Clone)]
pub struct EmbeddedClient {
    ops: Context,
}

impl EmbeddedClient {
    /// Run `operation` for the person `who` names, inside one request
    /// scope, as an HTTP request is: the bearer bound here is the one the
    /// writer and the stream check again.
    ///
    /// The operation is boxed, as the HTTP server boxes each request's
    /// handler: an append's state is tens of kilobytes, which a host's
    /// own future would otherwise carry inline for every call it awaits.
    async fn call<'a, T, F, Fut>(
        &'a self,
        who: &'a Credentials,
        operation: F,
    ) -> Result<T, ApiFailure>
    where
        F: FnOnce(&'a Context, Person, Option<&'a CommitteeId>) -> Fut,
        Fut: Future<Output = Result<T, ApiFailure>>,
    {
        self.ops.running()?;
        Box::pin(crate::auth::request(async move {
            let person = ops::identify(&self.ops, who.token()).await?;
            operation(&self.ops, person, who.caller.as_ref()).await
        }))
        .await
    }

    /// The person the bearer names (`401 unauthorized` if none).
    pub async fn identify(&self, who: &Credentials) -> Result<Name, ApiFailure> {
        self.call(who, |_, person, _| async move { Ok(person.0) })
            .await
    }

    /// `GET /v1/me`.
    pub async fn me(&self, who: &Credentials) -> Result<Me, ApiFailure> {
        self.call(who, |ops, person, caller| async move {
            ops::me(ops, &person, caller).await
        })
        .await
    }

    /// `GET /v1/committees/{committee}/events`.
    pub async fn events(
        &self,
        who: &Credentials,
        committee: &CommitteeId,
        query: EventsQuery,
    ) -> Result<EventsPage, ApiFailure> {
        self.call(who, |ops, person, caller| async move {
            ops::events(ops, &person, caller, committee.clone(), Ok(query)).await
        })
        .await
    }

    /// `POST /v1/committees/{event.committee}/events`.
    pub async fn append(
        &self,
        who: &Credentials,
        event: NewEvent,
    ) -> Result<AppendResponse, ApiFailure> {
        self.call(who, |ops, person, caller| async move {
            let committee = event.committee.clone();
            ops::append(ops, &person, caller, false, committee, event).await
        })
        .await
    }

    /// `GET /v1/committees/{committee}/threads`: the committee's task
    /// threads and their states, as the task board folds them.
    pub async fn threads(
        &self,
        who: &Credentials,
        committee: &CommitteeId,
        query: ThreadsQuery,
    ) -> Result<ThreadsPage, ApiFailure> {
        self.call(who, |ops, person, caller| async move {
            ops::threads(ops, &person, caller, committee.clone(), Ok(query)).await
        })
        .await
    }

    /// `GET /v1/committees/{committee}/memory`: the committee's memory
    /// points matching `query.q`.
    pub async fn memory(
        &self,
        who: &Credentials,
        committee: &CommitteeId,
        query: MemoryQuery,
    ) -> Result<MemoryResults, ApiFailure> {
        self.call(who, |ops, person, caller| async move {
            ops::memory(ops, &person, caller, committee.clone(), Ok(query)).await
        })
        .await
    }

    /// `POST /v1/committees/{committee}/proposals/{root}/resolve`: approve
    /// or reject the proposal at `root`, at `request.expected_revision`, as
    /// the person the bearer names (a person only).
    pub async fn resolve_proposal(
        &self,
        who: &Credentials,
        committee: &CommitteeId,
        root: Seq,
        request: ResolveProposalRequest,
    ) -> Result<ResolveProposalResponse, ApiFailure> {
        self.call(who, |ops, person, caller| async move {
            ops::resolve_proposal(ops, &person, caller, committee.clone(), root, request).await
        })
        .await
    }

    /// `GET /v1/committees/{committee}/stream`: the log after
    /// `query.after`, then live. With `query.senator` naming an agent, the
    /// subscription is that agent's connection; `watch_conferences` then
    /// also says the conferences it is seated in. The subscription ends when
    /// its reader is no longer admitted (the bearer revoked, the committee
    /// made private to them, the seat gone) or the server stops; resume
    /// with `after` set to the last [`Frame::Event`]'s seq.
    pub async fn subscribe(
        &self,
        who: &Credentials,
        committee: &CommitteeId,
        query: StreamQuery,
        watch_conferences: bool,
    ) -> Result<Subscription, ApiFailure> {
        let stopped = self.ops.stopped.clone();
        self.call(who, |ops, person, caller| async move {
            let feed = ops::subscribe(
                ops,
                &person,
                caller,
                committee.clone(),
                ops::Subscribe {
                    params: Ok(query),
                    last_event_id: Ok(None),
                    watch_conferences,
                },
            )
            .await?;
            Ok(Subscription::new(feed, stopped))
        })
        .await
    }
}

/// A committee stream's [`Frame`]s, as [`EmbeddedClient::subscribe`] opened
/// it. It ends once the server stops, whatever its feed holds.
pub struct Subscription {
    feed: Pin<Box<dyn Stream<Item = Frame> + Send>>,
    stopped: Option<watch::Receiver<bool>>,
}

impl Subscription {
    fn new(
        feed: impl Stream<Item = Frame> + Send + 'static,
        stopped: Option<watch::Receiver<bool>>,
    ) -> Self {
        // Woken by the stop while the feed waits.
        let stop = stopped.clone().map(|mut stopped| async move {
            // Err: the server is gone.
            let _ = stopped.wait_for(|stopped| *stopped).await;
        });
        let feed: Pin<Box<dyn Stream<Item = Frame> + Send>> = match stop {
            Some(stop) => Box::pin(feed.take_until(stop)),
            None => Box::pin(feed),
        };
        Self { feed, stopped }
    }
}

impl Stream for Subscription {
    type Item = Frame;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Frame>> {
        // Before the feed: it may hold a frame ready to release.
        if self
            .stopped
            .as_ref()
            .is_some_and(|stopped| *stopped.borrow())
        {
            return Poll::Ready(None);
        }
        self.feed.as_mut().poll_next(cx)
    }
}
