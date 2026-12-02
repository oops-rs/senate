//! A terminal-free Agent Client Protocol (ACP v1) client.
//!
//! [`client::spawn`] starts an agent on stdio and opens its session; a front
//! end (Senate's terminal UI, an app) sends [`AcpCommand`]s through the
//! returned [`AcpHandle`] and renders the [`AcpEvent`]s it receives. The
//! client serves the agent's `fs/*` and `terminal/*` requests itself and
//! answers `session/request_permission` by its [`Policy`], asking a front
//! end only when the policy says a person must decide.

pub mod client;
pub mod fs;
pub mod permission;
pub mod protocol;
pub mod rpc;
pub mod terminal;

pub use client::{AcpHandle, Config, Spawned, spawn, start};
pub use permission::{PermissionMode, Policy, Verdict};
pub use protocol::*;

#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "fake"))]
pub mod fake;
