//! Viewer lifecycle events shared by the CLI, daemon and host. This sink
//! works before the CLI has a terminal and outside the daemon's subscriber.

use std::io::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::paths::Paths;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptId(u64);

impl AttemptId {
    /// A fresh random id: not a `Default`, since no two attempts share one.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        let (random, _) = uuid::Uuid::new_v4().as_u64_pair();
        Self(random)
    }
}

impl std::fmt::Display for AttemptId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

#[derive(Clone, Copy)]
pub struct Trace<'a> {
    path: &'a Paths,
    pub(crate) id: AttemptId,
    component: &'static str,
}

impl<'a> Trace<'a> {
    pub fn new(path: &'a Paths, id: AttemptId, component: &'static str) -> Self {
        Self {
            path,
            id,
            component,
        }
    }

    pub(crate) fn paths(self) -> &'a Paths {
        self.path
    }

    // Pass only fixed vocabulary and identifiers from the attach protocol.
    // In particular, never record a request, error message, ticket or frame.
    pub fn event(self, phase: &'static str, fields: Value) {
        use crate::fsmode::OpenOptionsExt as _;
        let path = self.path.home().join("viewer-diagnostics.jsonl");
        if !crate::testenv::confined(&path) {
            return;
        }
        let mut options = std::fs::OpenOptions::new();
        options.append(true).create(true).mode(0o600);
        crate::fsmode::no_follow(&mut options);
        let Ok(mut file) = options.open(path) else {
            return;
        };
        if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
            return;
        }
        let mut line = json!({
            "at": chrono::Utc::now(),
            "attempt_id": self.id.to_string(),
            "component": self.component,
            "phase": phase,
            "detail": fields,
        })
        .to_string();
        line.push('\n');
        // One append per record, so concurrent processes do not interleave.
        let _ = file.write(line.as_bytes());
    }
}

// An anyhow context lets the caller retain its original error (including Busy)
// while Watch and the diagnostics sink show only a safe category.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Failure(pub(crate) &'static str);

pub(crate) fn category(error: &anyhow::Error) -> &'static str {
    error.downcast_ref::<Failure>().map_or_else(
        || {
            if error.is::<super::Busy>() {
                "busy"
            } else {
                "attach_io_failed"
            }
        },
        |failure| failure.0,
    )
}
