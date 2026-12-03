//! An [`ExternalToolProvider`]'s tools as native tools of a workspace.
//!
//! Workspaces are opened once per committee and model, but who asked
//! changes with every turn. So each tool is registered once, and a
//! `converse` run that offers them gets a session name of its own
//! ([`Runs::enter`]) under which its [`ExternalToolContext`] waits; the tool
//! finds the context by the name of the session calling it. A call from any
//! other run finds none and is refused.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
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

/// The context of every `converse` run in flight, by session name.
#[derive(Clone, Default)]
pub(crate) struct Runs {
    open: Arc<Mutex<HashMap<String, ExternalToolContext>>>,
    next: Arc<AtomicU64>,
}

impl Runs {
    fn open(&self) -> MutexGuard<'_, HashMap<String, ExternalToolContext>> {
        self.open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A session name of its own for one run under `base`, holding `ctx`
    /// until the returned guard drops.
    pub(crate) fn enter(&self, base: &str, ctx: ExternalToolContext) -> RunGuard {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let name = format!("{base}-{n}");
        self.open().insert(name.clone(), ctx);
        RunGuard {
            runs: self.clone(),
            name,
        }
    }

    fn context(&self, session: &str) -> Option<ExternalToolContext> {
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
        let Some(context) = self.runs.context(ctx.agent_name()) else {
            warn!(tool = %name, session = %ctx.agent_name(), "external tool called outside a conversation");
            return Err("This tool is not available here.".to_owned());
        };
        let call = ExternalToolCall {
            name: name.clone(),
            arguments: input,
        };
        match self.provider.invoke(context, call).await {
            Ok(ExternalToolOutcome::Immediate(text)) => {
                info!(tool = %name, "external tool answered");
                Ok(text)
            }
            Ok(ExternalToolOutcome::Background { task_ref, summary }) => {
                info!(tool = %name, %task_ref, "external tool went on in the background");
                Ok(background(&task_ref, &summary))
            }
            Err(error) => {
                info!(tool = %name, %error, "external tool came to nothing");
                Err(format!(
                    "{name} {error}. Tell the person plainly; do not retry it with other \
                     arguments to get around a refusal."
                ))
            }
        }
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
