//! An [Agent2Agent](https://a2a-protocol.org) (A2A v1.0) agent as a Senate
//! senator.
//!
//! Any agent that serves A2A over HTTP (JSON-RPC, with SSE for streaming)
//! can sit on a Senate committee: questions put to its senator become A2A
//! messages, and what the agent answers comes back into the thread. The
//! agent needs no terminal, no files and no process on the developer's
//! machine; this crate is the whole bridge.
//!
//! - [`protocol`]: the A2A v1.0 wire types (Agent Card, messages, tasks,
//!   streaming responses).
//! - [`client`]: an A2A client ([`A2aClient`]) and the per-request hook
//!   ([`A2aRequestCustomizer`]) through which a deployment attaches
//!   credentials, identity headers or routing, given the Senate message's
//!   verified [`Attribution`].
//! - [`senate`]: what the loop needs of a Senate ([`SenateApi`]), and
//!   [`HttpSenate`], its implementation over the server's HTTP + SSE API.
//! - [`seat`]: the senator loop ([`A2aSenator`]): presence, duty, the
//!   Senate thread ↔ A2A task mapping and the lifecycle between them.
//! - [`duty`]: a seat's one-line duty derived from an Agent Card.
//!
//! ```no_run
//! # async fn run() -> anyhow::Result<()> {
//! use std::sync::Arc;
//! use senate_a2a::{A2aClient, A2aSenator, HttpSenate, SeatConfig, StaticHeaders, Target};
//!
//! let headers = StaticHeaders::bearer(&std::env::var("AGENT_TOKEN")?)?;
//! let agent = A2aClient::connect(Target::parse("https://agent.example")?, Arc::new(headers)).await?;
//! let senate = HttpSenate::new("https://senate.example", &std::env::var("SENATE_TOKEN")?)?;
//! let config = SeatConfig::new("a2a-geo".parse()?, vec!["refund-v2".parse()?]);
//! let shutdown = senate_a2a::CancellationToken::new();
//! A2aSenator::new(Arc::new(senate), agent, config).run(shutdown).await
//! # }
//! ```

pub mod client;
pub mod duty;
pub mod protocol;
pub mod seat;
pub mod senate;

pub use client::{
    A2aClient, A2aRequestCustomizer, Attribution, OutboundRequest, Purpose, Sent, StaticHeaders,
    Target,
};
pub use seat::{A2aSenator, A2aThread, SeatConfig, ThreadKey, Threads};
pub use senate::{HttpSenate, SenateApi, SenateStream, StreamItem, sse_stream};
/// How a host stops [`A2aSenator::run`].
pub use tokio_util::sync::CancellationToken;
