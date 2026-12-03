//! Tools from outside Senate that the Speaker may use in agent mode.
//!
//! An embedder attaches one [`ExternalToolProvider`] to the
//! [`BasisBrain`](crate::BasisBrain)
//! ([`with_external_tools`](crate::BasisBrain::with_external_tools)). Its
//! [`tools`](ExternalToolProvider::tools) are offered to the model in every
//! `converse` turn beside the Speaker's own read-only tools; a tool whose name
//! is one of the Speaker's own (or is not a valid tool name, or repeats
//! another) is left out and logged, never offered.
//!
//! When the model calls one, the provider is handed the call and an
//! [`ExternalToolContext`]: who asked, where, and on which message, taken
//! from the chat event and the roster the engine holds, never from what the
//! model wrote. A provider decides what a caller may do from that context
//! alone; the model's arguments are only what to do.
//!
//! What the provider returns goes back to the model as the tool's result
//! (or its error), and the model writes the reply. Nothing here knows any
//! protocol: the provider is the only one that does.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use senate_core::{CommitteeId, Locale, Name};
use serde_json::Value;

/// One tool a provider offers.
#[derive(Debug, Clone, PartialEq)]
pub struct ExternalToolDef {
    /// The name the model calls it by: 1 to 64 of `[A-Za-z0-9_-]`, not one
    /// of the Speaker's own tools ([`is_reserved_tool_name`]).
    pub name: String,
    /// What it does and when to use it, for the model.
    pub description: String,
    /// JSON Schema of its arguments (an object schema).
    pub input_schema: Value,
}

/// A call the model made to one of a provider's tools.
#[derive(Debug, Clone, PartialEq)]
pub struct ExternalToolCall {
    pub name: String,
    pub arguments: Value,
}

/// Who asked and where, as the Speaker knows it from the chat event and the
/// roster: never from the model's arguments.
///
/// The default is the most restrictive: a guest, with nothing known.
#[derive(Debug, Clone, PartialEq)]
pub struct ExternalToolContext {
    /// The committee the group is bound to; `None` in a group bound to none.
    pub committee: Option<CommitteeId>,
    /// The platform's group the message came from.
    pub group_id: Option<String>,
    /// The platform message that started this turn.
    pub message_ref: Option<String>,
    /// The roster handle of the person who asked, when the sender is a
    /// person on the roster; `None` for a guest, an agent, or a simulated
    /// message (whose sender is whoever ran `senate chat send` said).
    pub principal_handle: Option<Name>,
    /// The chat platform, as its gateway names it.
    pub platform: Option<String>,
    /// The asker's account on `platform`, when it is known for certain: the
    /// gateway's id for a guest, the person's only account there for a
    /// person on the roster.
    pub platform_user_id: Option<String>,
    /// True unless `principal_handle` names a person on the roster.
    pub is_guest: bool,
    /// The language people are answered in.
    pub locale: Locale,
    /// Progress under `message_ref` while the tool works.
    pub progress: ProgressReporter,
}

impl Default for ExternalToolContext {
    fn default() -> Self {
        Self {
            committee: None,
            group_id: None,
            message_ref: None,
            principal_handle: None,
            platform: None,
            platform_user_id: None,
            is_guest: true,
            locale: Locale::default(),
            progress: ProgressReporter::none(),
        }
    }
}

impl ExternalToolContext {
    /// Show `label` under the message that started this turn, as step
    /// `step_id` (stable for one step of the work: `"lookup"`, `"call"`).
    /// Best effort: nothing happens when the surface shows no progress, or
    /// the reply has already closed it.
    pub fn report_progress(&self, step_id: &str, label: impl Into<String>) {
        self.progress.report(step_id, label.into());
    }
}

type Report = dyn Fn(&str, String) + Send + Sync;

/// Where [`ExternalToolContext::report_progress`] goes: the progress open
/// under the turn's message, or nowhere.
#[derive(Clone, Default)]
pub struct ProgressReporter(Option<Arc<Report>>);

impl ProgressReporter {
    /// Reports go nowhere.
    pub fn none() -> Self {
        Self(None)
    }

    /// Reports go to `report(step_id, label)`.
    pub fn from_fn(report: impl Fn(&str, String) + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(report)))
    }

    pub fn report(&self, step_id: &str, label: String) {
        if let Some(report) = &self.0 {
            report(step_id, label);
        }
    }

    /// Whether reports go anywhere.
    pub fn is_live(&self) -> bool {
        self.0.is_some()
    }
}

impl fmt::Debug for ProgressReporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_some() {
            "ProgressReporter(live)"
        } else {
            "ProgressReporter(none)"
        })
    }
}

/// Two reporters are equal when they report to the same place.
impl PartialEq for ProgressReporter {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// What a tool call came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalToolOutcome {
    /// Done: the text is the tool's result, for the model to answer from.
    Immediate(String),
    /// Handed to work that goes on after this turn and posts back to the
    /// thread itself. The model is told it started and is not to wait.
    Background { task_ref: String, summary: String },
}

/// Why a tool call came to nothing. Shown to the model as the tool's
/// error; the turn goes on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExternalToolError {
    /// Not allowed for this caller or here (a guest, say).
    #[error("refused: {0}")]
    Refused(String),
    /// What the tool needs is not reachable now.
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// It ran and failed.
    #[error("failed: {0}")]
    Failed(String),
}

/// Tools from outside Senate, offered to the Speaker in agent mode.
#[async_trait]
pub trait ExternalToolProvider: Send + Sync + 'static {
    /// The tools offered. Read once, when the provider is attached.
    fn tools(&self) -> Vec<ExternalToolDef>;

    /// Run `call` for the person `ctx` describes.
    async fn invoke(
        &self,
        ctx: ExternalToolContext,
        call: ExternalToolCall,
    ) -> Result<ExternalToolOutcome, ExternalToolError>;
}

/// The Speaker's own tool names, and the prefix of its answering tools
/// (`speaker_turn`, …): no external tool may take one.
pub fn is_reserved_tool_name(name: &str) -> bool {
    use crate::basis_brain::{AGENT_TOOLS, probe::PROBE_DIGEST};
    AGENT_TOOLS.contains(&name) || name == PROBE_DIGEST || name.starts_with("speaker_")
}

fn valid_tool_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A provider and the tools of it the Speaker offers: those whose names are
/// valid, not reserved, and not repeated.
#[derive(Clone)]
pub(crate) struct ExternalTools {
    pub(crate) provider: Arc<dyn ExternalToolProvider>,
    pub(crate) defs: Vec<ExternalToolDef>,
}

impl ExternalTools {
    pub(crate) fn new(provider: Arc<dyn ExternalToolProvider>) -> Self {
        let mut defs: Vec<ExternalToolDef> = Vec::new();
        for def in provider.tools() {
            let why = if !valid_tool_name(&def.name) {
                Some("not a valid tool name")
            } else if is_reserved_tool_name(&def.name) {
                Some("the name of one of the Speaker's own tools")
            } else if defs.iter().any(|d| d.name == def.name) {
                Some("offered twice")
            } else if !def.input_schema.is_object() {
                Some("its input schema is not a JSON object")
            } else {
                None
            };
            match why {
                Some(why) => tracing::warn!(tool = %def.name, why, "external tool left out"),
                None => defs.push(def),
            }
        }
        Self { provider, defs }
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.defs.iter().map(|d| d.name.as_str())
    }
}
