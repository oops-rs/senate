//! Senate HTTP/SSE transport over the SINS engine.
//! Without the HTTP feature this is a compatibility facade for embedded callers.
//!
//! ```no_run
//! # #[cfg(feature = "http")]
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! use senate_server::{Server, ServerConfig};
//!
//! let config = ServerConfig::load("senate-server.toml".as_ref())?;
//! let store = sins::storage::connect(&config.database_url).await?;
//! let running = Server::start(config, store).await?;
//! // In-process components share `the optional host admin`; `senated::Assembly` wires them.
//! running.shutdown().await?;
//! # Ok(())
//! # }
//! ```
#[cfg(feature = "http")]
pub use sins::engine::host::{BROADCAST_CAPACITY, NewIntelligentTask, STREAM_BUFFER};
#[cfg(feature = "http")]
use sins::engine::host::{auth, ops};
pub use sins::engine::{
    ApiFailure, Authenticate, Credentials, DEFAULT_BUILT_IN_NAME, DEFAULT_PRESENCE_GRACE_SECS,
    DelegationPolicy, Embedded, EmbeddedClient, Frame, SeatPolicyConfig, ServerError, StaticTokens,
    Subscription, TokenConfig, WatchdogConfig, bearer_token, default_built_in_name, embedded,
    redact_url,
};
#[cfg(feature = "http")]
pub use sins::{Admin, Administration, Client, Kernel, Observer};
#[cfg(feature = "http")]
mod http;
#[cfg(feature = "http")]
mod observe;
#[cfg(feature = "http")]
mod personal;
#[cfg(feature = "http")]
mod server;
#[cfg(not(feature = "http"))]
pub use config::Server;
#[cfg(feature = "http")]
pub use personal::Personal;
#[cfg(feature = "http")]
pub use server::{LocalBridge, Running, Server, ServerBuilder};
#[cfg(not(feature = "http"))]
pub use sins::engine::ServerBuilder;
mod config;
pub use config::{ConfigError, ServerConfig};
