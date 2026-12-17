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

use futures::Stream;
use senate_core::api::{AppendResponse, EventsPage, EventsQuery, Me, StreamQuery};
use senate_core::{CommitteeId, Name, NewEvent};

use crate::ops::{self, ApiFailure, Context, Frame, Person};
use crate::server::{Core, ServerError};

/// A server started with no listener. Dropping it stops the server without
/// waiting; prefer [`Embedded::shutdown`].
pub struct Embedded {
    core: Core,
    client: EmbeddedClient,
}

impl Embedded {
    pub(crate) fn new(core: Core, ops: Context) -> Self {
        Self {
            core,
            client: EmbeddedClient { ops },
        }
    }

    /// A handle for calling the server. Clones share the server.
    pub fn client(&self) -> EmbeddedClient {
        self.client.clone()
    }

    /// Evaluate every standing order's schedule as of `now`, at once, as
    /// [`Running::tick_standing_orders`](crate::Running) does.
    #[doc(hidden)]
    pub async fn tick_standing_orders(&self, now: chrono::DateTime<chrono::Utc>) {
        self.core.tick_standing_orders(now).await;
    }

    /// Stop the schedules, then the supervision tree (which ends every open
    /// [`Subscription`]), then release the log's engine lease: the HTTP
    /// server's shutdown with no listener in front.
    pub async fn shutdown(self) -> Result<(), ServerError> {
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
    async fn call<'a, T, F, Fut>(
        &'a self,
        who: &'a Credentials,
        operation: F,
    ) -> Result<T, ApiFailure>
    where
        F: FnOnce(&'a Context, Person, Option<&'a CommitteeId>) -> Fut,
        Fut: Future<Output = Result<T, ApiFailure>>,
    {
        crate::auth::request(async move {
            let person = ops::identify(&self.ops, who.token()).await?;
            operation(&self.ops, person, who.caller.as_ref()).await
        })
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
            Ok(Subscription(Box::pin(feed)))
        })
        .await
    }
}

/// A committee stream's [`Frame`]s, as [`EmbeddedClient::subscribe`] opened
/// it.
pub struct Subscription(Pin<Box<dyn Stream<Item = Frame> + Send>>);

impl Stream for Subscription {
    type Item = Frame;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Frame>> {
        self.0.as_mut().poll_next(cx)
    }
}
