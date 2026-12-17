//! The Senate server: the supervision tree over the log, the HTTP/SSE API
//! for bridges (`senate_core::api`), and [`ServerHub`], the
//! [`senate_core::Hub`] that in-process components (a gateway, the Speaker)
//! share with the HTTP layer.
//!
//! # Who is calling, and as whom
//!
//! A bearer token names a **person**. The person then acts as themselves or
//! as one of their own agents (`claude`); each request names which,
//! and the server checks it with
//! [`Roster::may_act_as`](senate_core::Roster::may_act_as). An agent not yet
//! on the roster is seated on its first contact. Presence, leases, cursors
//! and heartbeats are all per agent path.
//!
//! # Who presides
//!
//! The Speaker's seat ([`SpeakerSeat`](senate_core::SpeakerSeat)) is the
//! roster's, plus whether the built-in Speaker is attached
//! ([`ServerBuilder::built_in_speaker`]). When a senator holds it, its
//! person's session may write as `speaker` over HTTP: what only the Speaker
//! writes, `on_behalf_of` answers, relays. A person's message for one of
//! several agents is then put to the Speaker to route, and
//! `GET .../docket` ([`ServerHub::docket`]) lists what awaits it.
//!
//! # Seams
//!
//! - [`Authenticate`]: bearer token to person. Default [`StaticTokens`].
//! - The roster: [`ServerBuilder::roster`] takes a ready
//!   [`Roster`](senate_core::Roster); [`ServerHub::set_principals`] changes the
//!   people later. Default: the configuration's `[roster]`.
//!
//! # Features
//!
//! - `http` (default): the HTTP/SSE API, its listener, the machine-private
//!   router (`LocalBridge`) and the observer cards. Without it the crate
//!   links no HTTP stack, and the server starts only embedded:
//!   [`ServerBuilder::start_embedded`] starts the same supervision tree with
//!   no listener, and [`EmbeddedClient`] calls the same authenticated
//!   operations the HTTP handlers call ([`embedded`]).
//!
//! ```no_run
//! # #[cfg(feature = "http")]
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! use senate_server::{Server, ServerConfig};
//!
//! let config = ServerConfig::load("senate-server.toml".as_ref())?;
//! let store = senate_log::connect(&config.database_url).await?;
//! let running = Server::start(config, store).await?;
//! // In-process components share `running.hub`; `senated::Assembly` wires them.
//! running.shutdown().await?;
//! # Ok(())
//! # }
//! ```

// What the hub, its writers and its registry offer only to HTTP routes
// (conferences, standing-order intake, secretary work, webhooks, ...) stays
// compiled without the transport, so there is one engine and not two. It
// is dead in that build alone: the default build checks it as ever.
#[cfg_attr(not(feature = "http"), allow(dead_code, unused_imports))]
mod actors;
mod auth;
mod chairs;
mod config;
mod delegation;
pub mod embedded;
#[cfg(feature = "http")]
mod http;
#[cfg_attr(not(feature = "http"), allow(dead_code, unused_imports))]
mod hub;
mod office;
mod ops;
#[cfg_attr(not(feature = "http"), allow(dead_code, unused_imports))]
mod registry;
mod rules;
mod seats;
mod server;
pub mod watchdog;

pub use auth::{Authenticate, StaticTokens, bearer_token};
pub use config::{
    ConfigError, DEFAULT_PRESENCE_GRACE_SECS, DelegationPolicy, SeatPolicyConfig, ServerConfig,
    TokenConfig, WatchdogConfig, redact_url,
};
pub use embedded::{Credentials, Embedded, EmbeddedClient, Subscription};
pub use hub::{
    ActionSweep, BROADCAST_CAPACITY, LiveStream, NewIntelligentTask, STREAM_BUFFER, ServerHub,
};
pub use office::{DEFAULT_BUILT_IN_NAME, default_built_in_name};
pub use ops::{ApiFailure, Frame};
#[cfg(feature = "http")]
pub use server::{LocalBridge, Running};
pub use server::{Server, ServerBuilder, ServerError};
pub use watchdog::{Watchdog, WatchdogReport};

#[cfg(feature = "http")]
mod observe;
