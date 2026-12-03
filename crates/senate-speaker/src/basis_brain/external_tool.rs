//! An [`ExternalToolProvider`]'s tools as native tools of a workspace.
//!
//! Workspaces are opened once per committee and model, but who asked
//! changes with every turn. So each tool is registered once, and a
//! `converse` run that offers them gets a session name of its own
//! ([`Runs::enter`]) under which its [`ExternalToolContext`] and tool-call
//! budget wait; the tool finds the context by the name of the session calling
//! it. A call from any other run finds none and is refused.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use basis::async_trait;
use basis::tools::{
    ParallelToolContext, RuntimeToolDescriptor, ToolApprovalCategory, ToolDefinition,
    ToolDurability, ToolExecutionCategory, ToolExecutor, ToolResult, ToolSideEffectLevel,
};
use serde_json::Value;
use tracing::{info, warn};

use crate::external::{
    ExternalToolCall, ExternalToolContext, ExternalToolDef, ExternalToolOutcome,
    ExternalToolProvider,
};

/// Start appending a wrap-up hint when this many tool calls (including the
/// final terminal answering tool) remain in the run's budget.
const WRAP_UP_REMAINING: usize = 3;

struct RunEntry {
    context: ExternalToolContext,
    calls: AtomicUsize,
    budget: usize,
}

/// The context of every `converse` run in flight, by session name.
#[derive(Clone, Default)]
pub(crate) struct Runs {
    open: Arc<Mutex<HashMap<String, Arc<RunEntry>>>>,
    next: Arc<AtomicU64>,
}

impl Runs {
    fn open(&self) -> MutexGuard<'_, HashMap<String, Arc<RunEntry>>> {
        self.open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A session name of its own for one run under `base`, holding `ctx`
    /// and its `budget` until the returned guard drops.
    pub(crate) fn enter(&self, base: &str, ctx: ExternalToolContext, budget: usize) -> RunGuard {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let name = format!("{base}-{n}");
        self.open().insert(
            name.clone(),
            Arc::new(RunEntry {
                context: ctx,
                calls: AtomicUsize::new(0),
                budget: budget.max(1),
            }),
        );
        RunGuard {
            runs: self.clone(),
            name,
        }
    }

    fn entry(&self, session: &str) -> Option<Arc<RunEntry>> {
        self.open().get(session).cloned()
    }
}

/// Holds a run's context; dropped when the run is over.
pub(crate) struct RunGuard {
    runs: Runs,
    name: String,
}

impl RunGuard {
    pub(crate) fn session_name(&self) -> &str {
        &self.name
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        self.runs.open().remove(&self.name);
    }
}

pub(crate) struct ExternalTool {
    def: ExternalToolDef,
    provider: Arc<dyn ExternalToolProvider>,
    runs: Runs,
}

impl ExternalTool {
    pub(crate) fn new(
        def: ExternalToolDef,
        provider: Arc<dyn ExternalToolProvider>,
        runs: Runs,
    ) -> Self {
        Self {
            def,
            provider,
            runs,
        }
    }
}

impl ToolDefinition for ExternalTool {
    fn descriptor(&self) -> RuntimeToolDescriptor {
        RuntimeToolDescriptor::builder(&self.def.name)
            .description(&self.def.description)
            .input_schema(self.def.input_schema.clone())
            .side_effect_level(ToolSideEffectLevel::External)
            .durability(ToolDurability::Ephemeral)
            .execution_category(ToolExecutionCategory::ExclusivePersistentMutation)
            .approval_category(ToolApprovalCategory::Default)
            .build()
    }
}

#[async_trait]
impl ToolExecutor for ExternalTool {
    async fn execute(&self, ctx: ParallelToolContext, input: Value) -> ToolResult {
        let name = &self.def.name;
        let Some(entry) = self.runs.entry(ctx.agent_name()) else {
            warn!(tool = %name, session = %ctx.agent_name(), "external tool called outside a conversation");
            return Err("This tool is not available here.".to_owned());
        };
        let used = entry.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let remaining = entry.budget.saturating_sub(used);
        let call = ExternalToolCall {
            name: name.clone(),
            arguments: input,
        };
        match self.provider.invoke(entry.context.clone(), call).await {
            Ok(ExternalToolOutcome::Immediate(mut text)) => {
                info!(tool = %name, used, budget = entry.budget, "external tool answered");
                if let Some(hint) = wrap_up_hint(remaining) {
                    text.push_str(&hint);
                }
                Ok(text)
            }
            Ok(ExternalToolOutcome::Background { task_ref, summary }) => {
                info!(tool = %name, %task_ref, used, budget = entry.budget, "external tool went on in the background");
                let mut text = background(&task_ref, &summary);
                if let Some(hint) = wrap_up_hint(remaining) {
                    text.push_str(&hint);
                }
                Ok(text)
            }
            Err(error) => {
                info!(tool = %name, %error, used, budget = entry.budget, "external tool came to nothing");
                let mut msg = format!(
                    "{name} {error}. Tell the person plainly; do not retry it with other \
                     arguments to get around a refusal."
                );
                if let Some(hint) = wrap_up_hint(remaining) {
                    msg.push_str(&hint);
                }
                Err(msg)
            }
        }
    }
}

/// Notice appended to an external tool result when the run is close to its
/// tool-call budget, so the model stops digging and calls its terminal reply
/// tool instead of exhausting the turn.
pub(crate) fn wrap_up_hint(remaining: usize) -> Option<String> {
    if remaining <= 1 {
        Some(
            "\n\n[Senate budget notice: you have reached the tool-call limit for this turn. \
             Do not call any more search, read, or external tools — immediately call your \
             terminal answering tool now with what you have found so far.]"
                .to_owned(),
        )
    } else if remaining <= WRAP_UP_REMAINING {
        Some(format!(
            "\n\n[Senate budget notice: {remaining} tool calls remain in this turn (including \
             your final answering tool). Stop digging further and call your terminal answering \
             tool with a concise answer now.]"
        ))
    } else {
        None
    }
}

/// What the model is told of work handed to the background.
pub(crate) fn background(task_ref: &str, summary: &str) -> String {
    format!(
        "Started in the background (task {task_ref}): {summary}\n\
         The result will be posted to this thread when it is ready. Tell the person it has \
         started and that the result will follow here; do not wait for it, and do not say it \
         is done."
    )
}
