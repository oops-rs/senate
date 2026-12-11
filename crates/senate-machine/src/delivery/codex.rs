//! The Codex app-server adapter: push a batch into a Codex
//! thread as a second client of the app-server the developer's TUI
//! (`codex --remote`) is attached to.
//!
//! # Protocol, as observed against codex-cli 0.167
//!
//! The app-server's control socket (`codex app-server --listen unix://…`,
//! and the managed daemon of `codex app-server daemon start`) speaks
//! **WebSocket**, not newline-delimited JSON: an HTTP/1.1 upgrade, then one
//! JSON-RPC 2.0 message per text frame (the `jsonrpc` field is optional).
//! `codex app-server proxy` only tunnels bytes between stdio and that socket,
//! so the WebSocket framing is spoken through it too. [`ws`] is the minimal
//! client this needs.
//!
//! Per connection: `initialize` {clientInfo}, then the `initialized`
//! notification. Per push:
//!
//! 1. `thread/read` {threadId} → `thread.status.type`: `idle`, `active`
//!    (with `activeFlags`), `notLoaded` or `systemError`. A thread the
//!    app-server never loaded fails with `thread not loaded: <id>`.
//! 2. `idle` → `turn/start` {threadId, input: [{type: "text", text}]}.
//! 3. `active` → `thread/turns/list` {threadId, limit: 1, itemsView:
//!    "notLoaded"} (newest first) gives the running turn's id, then
//!    `turn/steer` {threadId, expectedTurnId, input}. A wrong id fails with
//!    `expected active turn id `x` but found `y``; a turn that ended
//!    meanwhile with `no active turn to steer`.
//! 4. A start or steer that fails is retried once from step 1.
//!
//! A thread stays loaded when the client that started it disconnects, and a
//! fresh connection may start or steer it without subscribing to it. (A
//! `turn/start` on a thread that is already active adds the input to the
//! running turn, so the race between step 1 and step 2 is harmless.)
//!
//! # Outcomes
//!
//! - Started or steered → `Injected`.
//! - The queried app-server does not have the thread loaded → `Unavailable`
//!   with `unreachable`. The session is marked stale until its next hook or
//!   a request from its verified native owner proves it is still active.
//! - No app-server, a protocol error, `systemError`, a timeout →
//!   `Unavailable`, not unreachable: the ladder's next rung holds the batch
//!   for the session and the daemon retries with backoff; each hook of the
//!   session retries it again. A Codex hook never hands items over as
//!   context: Codex leaves that context unanswered. A timeout
//!   after the request was written may mean the turn did start; the batch is
//!   then delivered twice rather than lost (at least once, as every path:
//!   [`crate::delivery`], "Delivery guarantee").
//!
//! The session-start brief needs no `thread/inject_items`: Codex runs the
//! SessionStart hook with the same `additionalContext` output as Claude Code.
//!
//! # A hosted thread's review mode, as observed against codex-cli 0.172
//!
//! The thread carries its approval policy, sandbox and approvals reviewer,
//! and that is where a hosted session's review mode
//! ([`crate::review_mode`]) is set, never on the hosted terminal's `codex
//! resume` command line:
//!
//! - `thread/start` takes `approvalPolicy`, `sandbox` (`read-only`,
//!   `workspace-write`) and `approvalsReviewer` (`user`, `auto_review`) and
//!   reports what is in force (`approvalPolicy`, `sandbox.type`,
//!   `approvalsReviewer`).
//! - `thread/resume` takes the same overrides, but only when it loads the
//!   thread: for a thread already loaded it ignores them, bypassing ones
//!   included (the app-server logs `thread/resume overrides ignored for
//!   loaded thread`). The daemon loads a hosted thread before its terminal
//!   resumes it, so the terminal's `-s`, `-a` or `--approve-for-me` would
//!   change nothing.
//! - `thread/settings/update` takes `approvalPolicy`, `approvalsReviewer`
//!   and `sandboxPolicy` (`{type: "readOnly" | "workspaceWrite"}`) for a
//!   loaded thread.
//! - A thread's sandbox is not restored when it is loaded again later (its
//!   reviewer is): a restore sets the mode again.
//! - The remote terminal sends no overrides on its `thread/resume`, and its
//!   `turn/start` for a turn a person types repeats the thread's approval
//!   policy, not `config.toml`'s: with `approval_policy = "never"` and
//!   `sandbox_mode = "danger-full-access"` configured, a typed turn left a
//!   `read-only` thread as it was.

pub mod ws;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Child;

use super::{Batch, DeliveryAdapter, DeliveryOutcome};
use crate::review_mode::CodexReview;
use crate::session::{Runtime, Session};
use ws::WebSocket;

/// `clientInfo.name` the bridge introduces itself with.
pub const CLIENT_NAME: &str = "senate";

/// `[codex]` in `senate.toml`.
///
/// ```toml
/// [codex]
/// # Default: spawn `codex app-server proxy` (the managed daemon).
/// listen = "unix:///path/to/app-server.sock"
/// # The codex CLI used for the proxy (default: `codex` on PATH).
/// bin = "/opt/homebrew/bin/codex"
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostedAppServer {
    #[default]
    Dedicated,
    Shared,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct CodexConfig {
    #[serde(default)]
    pub listen: Option<String>,
    #[serde(default)]
    pub bin: Option<PathBuf>,
    #[serde(default)]
    pub hosted_app_server: HostedAppServer,
}

#[derive(Deserialize)]
struct ConfigFile {
    #[serde(default)]
    codex: CodexConfig,
}

impl CodexConfig {
    /// The `[codex]` table of the bridge config at `path`; the defaults when
    /// the file or the table is missing.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("reading {}: {e}", path.display())),
        };
        let file: ConfigFile = toml::from_str(&text)
            .map_err(|e| format!("parsing [codex] in {}: {e}", path.display()))?;
        file.codex.transport()?;
        Ok(file.codex)
    }

    pub fn transport(&self) -> Result<Transport, String> {
        match self.listen.as_deref().map(str::trim) {
            None | Some("") => Ok(Transport::Proxy {
                program: self
                    .bin
                    .clone()
                    .map(native_program)
                    .unwrap_or_else(default_program),
            }),
            Some(url) => match url.strip_prefix("unix://") {
                Some(path) if path.starts_with('/') => Ok(Transport::Unix(PathBuf::from(path))),
                _ => Err(format!(
                    "codex.listen must be unix:///absolute/path, got {url:?}"
                )),
            },
        }
    }
}

/// `codex` on `PATH`. On Unix the name, resolved when it runs. On Windows
/// the program found on `PATH`: `codex.exe`, or the Codex binary inside the
/// npm package that `codex.cmd` starts, since `CreateProcess` runs no
/// `.cmd`.
fn default_program() -> PathBuf {
    #[cfg(windows)]
    if let Some(found) = crate::install::find_on_path("codex") {
        return native_program(found);
    }
    PathBuf::from("codex")
}

/// The executable behind `program`. npm installs Codex on Windows as
/// `codex.cmd`, a batch file that runs `node …\@openai\codex\bin\codex.js`,
/// which in turn runs the platform package's `codex.exe`: that binary is
/// the one to start (a batch file cannot be spawned directly, and through
/// `cmd /c` its arguments would be reparsed), and the one a running
/// session's process is. Anything else is returned as it is.
pub(crate) fn native_program(program: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if program
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("codex.cmd"))
        && let Some(dir) = program.parent()
    {
        let package = dir.join(r"node_modules\@openai\codex\node_modules\@openai");
        for (platform, triple) in [
            ("codex-win32-x64", "x86_64-pc-windows-msvc"),
            ("codex-win32-arm64", "aarch64-pc-windows-msvc"),
        ] {
            let exe = package
                .join(platform)
                .join("vendor")
                .join(triple)
                .join(r"bin\codex.exe");
            if exe.is_file() {
                return exe;
            }
        }
    }
    program
}

/// How the bridge reaches the app-server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    /// `<program> app-server proxy`: stdio tunnelled to the running managed
    /// daemon's control socket, wherever Codex keeps it.
    Proxy { program: PathBuf },
    /// The control socket itself.
    Unix(PathBuf),
}

impl Transport {
    pub(crate) fn remote(&self) -> String {
        match self {
            Self::Unix(path) => format!("unix://{}", path.display()),
            Self::Proxy { .. } => "unix://".into(),
        }
    }
}

impl std::fmt::Display for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Proxy { program } => write!(f, "{} app-server proxy", program.display()),
            Self::Unix(path) => write!(f, "unix://{}", path.display()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CodexError {
    #[error("cannot reach the Codex app-server ({transport}): {reason}")]
    Connect { transport: String, reason: String },
    /// Nothing answers where the app-server should be: its daemon is not
    /// running. Said plainly, with the command that starts it.
    #[error("{}", daemon_down(.transport))]
    DaemonDown { transport: Transport },
    #[error("Codex app-server connection: {0}")]
    Io(#[from] std::io::Error),
    #[error("Codex app-server connection: {0}")]
    Protocol(String),
    #[error("Codex app-server answered {method} with error {code}: {message}")]
    Rpc {
        method: String,
        code: i64,
        message: String,
    },
    #[error("Codex thread {0} is not loaded in the app-server")]
    NotLoaded(String),
    #[error("Codex thread {0} is in systemError")]
    SystemError(String),
    #[error("Codex app-server did not answer in time")]
    Timeout,
}

/// The commands that start the managed app-server daemon.
pub const DAEMON_START: &str = "codex app-server daemon start";
pub const DAEMON_BOOTSTRAP: &str = "codex app-server daemon bootstrap";

fn daemon_down(transport: &Transport) -> String {
    match transport {
        Transport::Proxy { .. } => format!(
            "the Codex app-server daemon is not running. Start it with `{DAEMON_START}`, \
             or `{DAEMON_BOOTSTRAP}` to keep it running"
        ),
        Transport::Unix(path) => format!(
            "no Codex app-server is listening on {} (codex.listen in senate.toml). Start the \
             app-server there, or remove codex.listen and use the managed daemon \
             (`{DAEMON_BOOTSTRAP}`)",
            path.display()
        ),
    }
}

impl CodexError {
    /// Whether this says the app-server is not running at all.
    pub fn is_daemon_down(&self) -> bool {
        matches!(self, Self::DaemonDown { .. })
    }

    fn from_rpc(method: &str, thread: &str, error: &Value) -> Self {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if message.starts_with("thread not loaded") || message.starts_with("thread not found") {
            return Self::NotLoaded(thread.to_string());
        }
        Self::Rpc {
            method: method.to_string(),
            code,
            message,
        }
    }
}

/// `thread.status.type`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadState {
    Idle,
    Active { flags: Vec<String> },
    NotLoaded,
    SystemError,
    Other(String),
}

impl ThreadState {
    fn parse(status: &Value) -> Self {
        match status.get("type").and_then(Value::as_str).unwrap_or("") {
            "idle" => Self::Idle,
            "active" => Self::Active {
                flags: status
                    .get("activeFlags")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            "notLoaded" => Self::NotLoaded,
            "systemError" => Self::SystemError,
            other => Self::Other(other.to_string()),
        }
    }
}

/// What a push did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pushed {
    /// The thread was idle: a new turn.
    Started { turn: String },
    /// The thread was busy: the text joined its running turn.
    Steered { turn: String },
}

/// One JSON-RPC connection to the app-server.
pub struct AppServer {
    ws: WebSocket,
    next_id: u64,
    /// The proxy process, killed when the connection is dropped.
    _child: Option<Child>,
}

impl AppServer {
    /// Connect, upgrade, `initialize`.
    pub async fn connect(transport: &Transport) -> Result<Self, CodexError> {
        Self::connect_with_settings(transport, false, None).await
    }

    pub(crate) async fn connect_with_settings(
        transport: &Transport,
        experimental: bool,
        home: Option<&Path>,
    ) -> Result<Self, CodexError> {
        let connect_error = |reason: String| CodexError::Connect {
            transport: transport.to_string(),
            reason,
        };
        let down = || CodexError::DaemonDown {
            transport: transport.clone(),
        };
        let (ws, child) = match transport {
            Transport::Unix(path) => {
                let stream = crate::local::Stream::connect(path).await.map_err(|e| {
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound
                            | std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::BrokenPipe
                    ) {
                        down()
                    } else {
                        connect_error(e.to_string())
                    }
                })?;
                let ws = WebSocket::handshake(Box::new(stream))
                    .await
                    .map_err(|e| connect_error(e.to_string()))?;
                (ws, None)
            }
            Transport::Proxy { program } => {
                let mut command = tokio::process::Command::new(program);
                if let Some(home) = home {
                    command.env("CODEX_HOME", home);
                }
                let mut child = command
                    .args(["app-server", "proxy"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(|e| connect_error(e.to_string()))?;
                let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
                    return Err(connect_error("the proxy has no stdio".into()));
                };
                // With no daemon running, the proxy exits and the upgrade
                // reads end of file (or its stdin is already closed).
                let ws = WebSocket::handshake(Box::new(tokio::io::join(stdout, stdin)))
                    .await
                    .map_err(|e| {
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::BrokenPipe
                        ) {
                            down()
                        } else {
                            connect_error(e.to_string())
                        }
                    })?;
                (ws, Some(child))
            }
        };
        let mut server = Self {
            ws,
            next_id: 1,
            _child: child,
        };
        let mut params =
            json!({"clientInfo": {"name": CLIENT_NAME, "version": env!("CARGO_PKG_VERSION")}});
        if experimental {
            params["capabilities"] = json!({"experimentalApi": true});
        }
        server.request("initialize", "", params).await?;
        server.notify("initialized", json!({})).await?;
        Ok(server)
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), CodexError> {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.ws.send_text(&msg.to_string()).await?;
        Ok(())
    }

    /// One request; notifications and server requests that arrive first
    /// are skipped. `thread` names the thread errors are about.
    async fn request(
        &mut self,
        method: &str,
        thread: &str,
        params: Value,
    ) -> Result<Value, CodexError> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.ws.send_text(&msg.to_string()).await?;
        loop {
            let text = self.ws.recv_text().await?;
            let Ok(reply) = serde_json::from_str::<Value>(&text) else {
                return Err(CodexError::Protocol(format!(
                    "not JSON: {}",
                    text.chars().take(200).collect::<String>()
                )));
            };
            if reply.get("method").is_some() || reply.get("id") != Some(&json!(id)) {
                continue;
            }
            if let Some(error) = reply.get("error") {
                return Err(CodexError::from_rpc(method, thread, error));
            }
            return Ok(reply.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// The first page suffices: a continuation also rules out a proven idle daemon.
    pub async fn has_loaded_threads(&mut self) -> Result<bool, CodexError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            data: Vec<String>,
            next_cursor: Option<String>,
        }
        let result = self
            .request("thread/loaded/list", "", json!({"limit": 1}))
            .await?;
        let page: Page = serde_json::from_value(result)
            .map_err(|e| CodexError::Protocol(format!("thread/loaded/list: {e}")))?;
        Ok(!page.data.is_empty() || page.next_cursor.is_some())
    }

    /// Codex's `model/list` catalog, hidden models included.
    pub(crate) async fn models(&mut self) -> Result<Vec<CodexModel>, CodexError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            data: Vec<Value>,
            next_cursor: Option<String>,
        }

        let mut models = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut cursor = None;
        loop {
            let result = self
                .request(
                    "model/list",
                    "",
                    json!({"includeHidden": true, "cursor": cursor}),
                )
                .await?;
            let page: Page = serde_json::from_value(result)
                .map_err(|e| CodexError::Protocol(format!("model/list: {e}")))?;
            for row in &page.data {
                models.push(CodexModel::from_row(row).ok_or_else(|| {
                    CodexError::Protocol(format!("model/list: a model without an id: {row}"))
                })?);
            }
            let Some(next) = page.next_cursor else {
                return Ok(models);
            };
            if !seen.insert(next.clone()) {
                return Err(CodexError::Protocol(
                    "model/list repeated its cursor".into(),
                ));
            }
            cursor = Some(next);
        }
    }

    /// A new thread in `cwd`, in `review`'s mode when one is set
    /// ([`crate::review_mode`]). The second value warns when the thread did
    /// not take the mode as asked (a managed Codex may hold it to another);
    /// a thread that came up with no review at all is an error.
    pub(crate) async fn create_thread(
        &mut self,
        cwd: &Path,
        review: Option<CodexReview>,
    ) -> Result<(String, Option<String>), CodexError> {
        let mut params = json!({"cwd": cwd});
        if let Some(review) = review {
            Self::review_overrides(&mut params, review);
        }
        let result = self.request("thread/start", "", params).await?;
        let id = result
            .pointer("/thread/id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| CodexError::Protocol("thread/start returned no thread ID".into()))?;
        let warning = review
            .map(|review| Self::review_checked(&result, review))
            .transpose()?
            .flatten();
        Ok((id, warning))
    }

    /// `review` as the overrides `thread/start` and `thread/resume` take.
    /// `thread/start` applies them. `thread/resume` applies them only to a
    /// thread it loads: for one already loaded the app-server ignores them
    /// (which is why a hosted terminal's own `codex resume -s … -a …` would
    /// change nothing, and why [`Self::apply_review`] checks).
    fn review_overrides(params: &mut Value, review: CodexReview) {
        params["approvalPolicy"] = json!(review.approval_policy);
        params["sandbox"] = json!(review.sandbox.mode());
        params["approvalsReviewer"] = json!(review.approvals_reviewer);
    }

    /// Why the settings a thread reports (`thread/start`'s or
    /// `thread/resume`'s result) are not `review`'s; `None` when they are.
    pub(crate) fn review_warning(effective: &Value, review: CodexReview) -> Option<String> {
        let text = |pointer: &str| effective.pointer(pointer).and_then(Value::as_str);
        let differs: Vec<String> = [
            (
                "approval policy",
                review.approval_policy,
                text("/approvalPolicy"),
            ),
            ("sandbox", review.sandbox.policy(), text("/sandbox/type")),
            (
                "reviewer",
                review.approvals_reviewer,
                text("/approvalsReviewer"),
            ),
        ]
        .into_iter()
        .filter(|(_, wanted, actual)| *actual != Some(*wanted))
        .map(|(label, wanted, actual)| {
            format!(
                "{label} {} (wanted {wanted})",
                actual.unwrap_or("unreported")
            )
        })
        .collect();
        (!differs.is_empty()).then(|| {
            format!(
                "Codex: review mode {} is not in force: {}",
                review.mode,
                differs.join(", ")
            )
        })
    }

    /// What [`Self::review_warning`] says of a thread a mode was asked
    /// for, unless the thread reports no review at all (it never asks, or
    /// has no sandbox): then the launch is refused instead of run so.
    fn review_checked(
        effective: &Value,
        review: CodexReview,
    ) -> Result<Option<String>, CodexError> {
        let text = |pointer: &str| effective.pointer(pointer).and_then(Value::as_str);
        let unreviewed = text("/approvalPolicy") == Some("never")
            || matches!(
                text("/sandbox/type"),
                Some("dangerFullAccess" | "externalSandbox")
            );
        match Self::review_warning(effective, review) {
            Some(warning) if unreviewed => Err(CodexError::Protocol(format!(
                "{warning}; not starting a session that skips review"
            ))),
            warning => Ok(warning),
        }
    }

    /// Put an existing thread in `review`'s mode, before its terminal
    /// resumes it. Codex does not restore a thread's sandbox with the
    /// thread, so a restore sets the mode again: on the `thread/resume` that
    /// loads it, and, when the thread was loaded already (those overrides
    /// are then ignored), with `thread/settings/update`. The warning says
    /// what is still not in force after both; a thread left with no review
    /// at all is an error.
    pub(crate) async fn apply_review(
        &mut self,
        id: &str,
        review: CodexReview,
    ) -> Result<Option<String>, CodexError> {
        let effective = self.load_hosted_thread(id, Some(review)).await?;
        if Self::review_warning(&effective, review).is_none() {
            return Ok(None);
        }
        self.request(
            "thread/settings/update",
            id,
            json!({
                "threadId": id,
                "approvalPolicy": review.approval_policy,
                "approvalsReviewer": review.approvals_reviewer,
                "sandboxPolicy": {"type": review.sandbox.policy()},
            }),
        )
        .await?;
        let effective = self.hosted_settings(id).await?;
        Self::review_checked(&effective, review)
    }

    pub(crate) async fn update_hosted_settings(
        &mut self,
        id: &str,
        choice: &crate::ipc::HostedModel,
    ) -> Result<(), CodexError> {
        let mut params = json!({"threadId": id});
        if let Some(model) = &choice.model {
            params["model"] = json!(model);
        }
        if let Some(effort) = &choice.effort {
            params["effort"] = json!(effort);
        }
        if let Some(tier) = Self::service_tier(choice) {
            params["serviceTier"] = json!(tier);
        }
        self.request("thread/settings/update", id, params).await?;
        Ok(())
    }

    /// The `serviceTier` a speed asks the app-server for. Codex's own
    /// `service_tier = "fast"` reaches the wire as `priority`, the id its
    /// model catalog lists for Fast (the app-server still maps a `fast` it
    /// receives, as a legacy value). Any other speed (`ultrafast`, `flex`,
    /// `default`) is sent as given, for Codex to judge.
    pub(crate) fn service_tier(choice: &crate::ipc::HostedModel) -> Option<&str> {
        choice.speed.as_deref().map(|speed| match speed {
            "fast" => "priority",
            other => other,
        })
    }

    /// A resume without overrides reports effective server settings. It also
    /// loads an existing thread when a restore's TUI has not resumed it yet.
    pub(crate) async fn hosted_settings(&mut self, id: &str) -> Result<Value, CodexError> {
        self.load_hosted_thread(id, None).await
    }

    /// [`Self::hosted_settings`], asking for `review`'s mode on the way: it
    /// is taken when this resume is what loads the thread.
    pub(crate) async fn load_hosted_thread(
        &mut self,
        id: &str,
        review: Option<CodexReview>,
    ) -> Result<Value, CodexError> {
        let mut params = json!({"threadId": id, "excludeTurns": true});
        if let Some(review) = review {
            Self::review_overrides(&mut params, review);
        }
        self.request("thread/resume", id, params).await
    }

    pub(crate) fn hosted_settings_warning(
        effective: &Value,
        choice: &crate::ipc::HostedModel,
    ) -> Option<String> {
        let messages: Vec<_> = [
            ("model", "model", choice.model.as_deref()),
            ("reasoningEffort", "effort", choice.effort.as_deref()),
            ("serviceTier", "speed", Self::service_tier(choice)),
        ]
        .into_iter()
        .filter_map(|(key, label, requested)| {
            let expected = requested?;
            match effective.get(key) {
                Some(Value::String(actual)) if actual == expected => None,
                Some(Value::String(actual)) => Some(format!(
                    "requested {label} {expected}, running with {actual}"
                )),
                Some(Value::Null) => Some(format!(
                    "requested {label} {expected}, app-server reports no explicit {label}"
                )),
                _ => Some(format!(
                    "app-server did not report the requested {label} {expected}"
                )),
            }
        })
        .collect();
        (!messages.is_empty()).then(|| format!("Codex: {}", messages.join(", ")))
    }

    pub(crate) async fn seed_hosted_thread(&mut self, id: &str) -> Result<(), CodexError> {
        // A newly created thread needs history for the TUI's resume bootstrap.
        self.request(
            "thread/inject_items",
            id,
            json!({
                "threadId": id,
                "items": [{
                    "type": "message",
                    "role": "developer",
                    "content": [{"type": "input_text", "text": "Senate started this session."}]
                }]
            }),
        )
        .await?;
        Ok(())
    }

    /// Give the thread the name the TUI and `codex resume` show for it.
    pub(crate) async fn name_thread(&mut self, id: &str, name: &str) -> Result<(), CodexError> {
        self.request("thread/name/set", id, json!({"threadId": id, "name": name}))
            .await?;
        Ok(())
    }

    pub(crate) async fn archive_thread(&mut self, id: &str) -> Result<(), CodexError> {
        self.request("thread/archive", id, json!({"threadId": id}))
            .await?;
        Ok(())
    }

    pub async fn thread_state(&mut self, thread: &str) -> Result<ThreadState, CodexError> {
        let r = self
            .request("thread/read", thread, json!({"threadId": thread}))
            .await?;
        let status = r
            .pointer("/thread/status")
            .ok_or_else(|| CodexError::Protocol("thread/read: no thread.status".into()))?;
        Ok(ThreadState::parse(status))
    }

    /// The running turn's id, newest turn first.
    pub async fn active_turn(&mut self, thread: &str) -> Result<Option<String>, CodexError> {
        let r = self
            .request(
                "thread/turns/list",
                thread,
                json!({"threadId": thread, "limit": 1, "itemsView": "notLoaded"}),
            )
            .await?;
        let turns = r["data"]
            .as_array()
            .ok_or_else(|| CodexError::Protocol("thread/turns/list: missing data".into()))?;
        let Some(turn) = turns.first() else {
            return Ok(None);
        };
        match turn["status"].as_str() {
            Some("inProgress") => turn["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(|id| Some(id.to_owned()))
                .ok_or_else(|| CodexError::Protocol("active turn has no ID".into())),
            Some("completed" | "interrupted" | "failed") => Ok(None),
            _ => Err(CodexError::Protocol(
                "thread/turns/list: unknown turn status".into(),
            )),
        }
    }

    /// An interrupt acknowledgement precedes completion. Check the turn again,
    /// including when it finished naturally while the request was in flight.
    pub(crate) async fn interrupt_for_stop(&mut self, thread: &str) -> Result<(), CodexError> {
        let mut interrupted = None;
        loop {
            let turn = match self.active_turn(thread).await {
                Ok(Some(turn)) => turn,
                Ok(None) | Err(CodexError::NotLoaded(_)) => return Ok(()),
                Err(error) => return Err(error),
            };
            if interrupted.as_ref() != Some(&turn) {
                if let Err(error) = self
                    .request(
                        "turn/interrupt",
                        thread,
                        json!({"threadId": thread, "turnId": turn}),
                    )
                    .await
                {
                    match error {
                        CodexError::NotLoaded(_) => return Ok(()),
                        CodexError::Rpc { .. } => match self.active_turn(thread).await {
                            Ok(None) | Err(CodexError::NotLoaded(_)) => return Ok(()),
                            Ok(Some(active)) if active != turn => continue,
                            _ => return Err(error),
                        },
                        _ => return Err(error),
                    }
                }
                interrupted = Some(turn);
            }
            tokio::time::sleep(Duration::from_millis(75)).await;
        }
    }

    pub async fn turn_start(&mut self, thread: &str, text: &str) -> Result<String, CodexError> {
        let r = self
            .request(
                "turn/start",
                thread,
                json!({"threadId": thread, "input": [{"type": "text", "text": text}]}),
            )
            .await?;
        Ok(r.pointer("/turn/id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    pub async fn turn_steer(
        &mut self,
        thread: &str,
        turn: &str,
        text: &str,
    ) -> Result<String, CodexError> {
        let r = self
            .request(
                "turn/steer",
                thread,
                json!({
                    "threadId": thread,
                    "expectedTurnId": turn,
                    "input": [{"type": "text", "text": text}],
                }),
            )
            .await?;
        Ok(r.get("turnId")
            .and_then(Value::as_str)
            .unwrap_or(turn)
            .to_string())
    }

    /// Put `text` into the thread: a new turn when idle, the running turn
    /// when busy. A start or steer the app-server refuses (the turn changed
    /// under us) is retried once from a fresh read.
    pub async fn push(&mut self, thread: &str, text: &str) -> Result<Pushed, CodexError> {
        let mut retried = false;
        loop {
            let attempt = match self.thread_state(thread).await? {
                ThreadState::Idle => self
                    .turn_start(thread, text)
                    .await
                    .map(|turn| Pushed::Started { turn }),
                ThreadState::Active { .. } => match self.active_turn(thread).await? {
                    Some(turn) => self
                        .turn_steer(thread, &turn, text)
                        .await
                        .map(|turn| Pushed::Steered { turn }),
                    // Between turns: read again.
                    None => Err(CodexError::Protocol(format!(
                        "thread {thread} is active but has no turn in progress"
                    ))),
                },
                ThreadState::NotLoaded => return Err(CodexError::NotLoaded(thread.to_string())),
                ThreadState::SystemError => {
                    return Err(CodexError::SystemError(thread.to_string()));
                }
                ThreadState::Other(s) => {
                    return Err(CodexError::Protocol(format!(
                        "thread {thread} has an unknown status {s:?}"
                    )));
                }
            };
            match attempt {
                Err(e @ (CodexError::Rpc { .. } | CodexError::Protocol(_))) if !retried => {
                    tracing::debug!(thread, "Codex push refused ({e}); reading the thread again");
                    retried = true;
                }
                other => return other,
            }
        }
    }
}

/// A connection subscribed to one thread ([`AppServer::subscribe`]), split
/// so one task reads while answers are written.
pub struct Subscription {
    pub reader: ws::WsReader,
    pub writer: ws::WsWriter,
    pub(crate) approvals_clear: bool,
    _child: Option<Child>,
}

impl AppServer {
    /// `thread/resume {threadId, excludeTurns: true}`: rejoin the running
    /// thread, so this connection hears its events and server requests
    /// ([`crate::approvals`]).
    pub async fn subscribe(mut self, thread: &str) -> Result<Subscription, CodexError> {
        let resumed = self
            .request(
                "thread/resume",
                thread,
                json!({"threadId": thread, "excludeTurns": true}),
            )
            .await?;
        let approvals_clear = resumed
            .pointer("/thread/status")
            .is_some_and(|status| match status.get("type").and_then(Value::as_str) {
                Some("idle") => true,
                Some("active") => status
                    .get("activeFlags")
                    .and_then(Value::as_array)
                    .is_some_and(|flags| !flags.iter().any(|flag| flag == "waitingOnApproval")),
                _ => false,
            });
        let (reader, writer) = self.ws.into_split();
        Ok(Subscription {
            reader,
            writer,
            approvals_clear,
            _child: self._child,
        })
    }
}

/// Connect, push, disconnect, all within `timeout`.
pub async fn push_once(
    transport: &Transport,
    thread: &str,
    text: &str,
    timeout: Duration,
) -> Result<Pushed, CodexError> {
    let run = async {
        let mut server = AppServer::connect(transport).await?;
        server.push(thread, text).await
    };
    tokio::time::timeout(timeout, run)
        .await
        .unwrap_or(Err(CodexError::Timeout))
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Routes(
    std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, Transport>>>,
);

impl Routes {
    pub(crate) fn select(&self, session: &str, fallback: &Transport) -> Transport {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session)
            .cloned()
            .unwrap_or_else(|| fallback.clone())
    }

    pub(crate) fn set(&self, session: &str, transport: Option<Transport>) {
        let mut routes = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(transport) = transport {
            routes.insert(session.to_owned(), transport);
        } else {
            routes.remove(session);
        }
    }

    pub(crate) fn retain(&self, sessions: &[String]) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|session, _| sessions.contains(session));
    }
}

#[derive(Clone)]
pub(crate) struct BackendLookup {
    pub store: std::sync::Arc<crate::state::Store>,
    pub home: PathBuf,
}

impl std::fmt::Debug for BackendLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackendLookup")
            .field("home", &self.home)
            .finish_non_exhaustive()
    }
}

impl BackendLookup {
    pub(crate) fn dedicated(
        &self,
        session: &str,
    ) -> Result<Option<Transport>, crate::state::StoreError> {
        let paths = crate::Paths::new(&self.home);
        Ok(self
            .store
            .codex_backend(session)?
            .map(|id| Transport::Unix(crate::host::codex_backend::socket(&paths, &id))))
    }
}

/// The ladder rung for Codex sessions.
#[derive(Debug, Clone)]
pub struct CodexAppServerAdapter {
    pub transport: Transport,
    pub(crate) routes: Routes,
    pub(crate) lookup: Option<BackendLookup>,
    /// Bound on one whole push (connect, read, start or steer).
    pub timeout: Duration,
}

#[async_trait]
impl DeliveryAdapter for CodexAppServerAdapter {
    fn name(&self) -> &'static str {
        "codex-app-server"
    }

    fn can_push(&self, session: &Session) -> bool {
        session.runtime == Runtime::Codex
    }

    async fn deliver(&self, session: &Session, batch: &Batch) -> DeliveryOutcome {
        if session.runtime != Runtime::Codex {
            return DeliveryOutcome::unavailable("not a Codex session");
        }
        let transport = match self
            .lookup
            .as_ref()
            .map(|lookup| lookup.dedicated(&session.session_id))
            .transpose()
        {
            Ok(route) => route.flatten().unwrap_or_else(|| self.transport.clone()),
            Err(error) => {
                return DeliveryOutcome::unavailable(format!(
                    "could not resolve Codex backend: {error}"
                ));
            }
        };
        match push_once(&transport, &session.session_id, &batch.text, self.timeout).await {
            Ok(pushed) => {
                tracing::debug!(session = %session.session_id, ?pushed, "pushed into Codex");
                DeliveryOutcome::Injected
            }
            Err(e @ CodexError::NotLoaded(_)) => DeliveryOutcome::Unavailable {
                reason: e.to_string(),
                unreachable: true,
            },
            Err(e) => DeliveryOutcome::unavailable(e.to_string()),
        }
    }
}

/// One row of Codex's `model/list`: what Senate fits a launch to. A list
/// the row leaves out is `None`, unknown, and judged by Codex itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodexModel {
    pub(crate) id: String,
    pub(crate) is_default: bool,
    /// `supportedReasoningEfforts[].reasoningEffort`.
    pub(crate) efforts: Option<Vec<String>>,
    /// Service tier ids beyond standard: `serviceTiers[].id`, or an older
    /// catalog's bare `additionalSpeedTiers`.
    pub(crate) tiers: Option<Vec<String>>,
}

impl CodexModel {
    pub(crate) fn from_row(row: &Value) -> Option<Self> {
        let id = row.get("id").or_else(|| row.get("model"))?.as_str()?;
        let strings = |list: &Value, key: Option<&str>| -> Vec<String> {
            list.as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| match key {
                    Some(key) => item.get(key)?.as_str(),
                    None => item.as_str(),
                })
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
                .collect()
        };
        let efforts = row
            .get("supportedReasoningEfforts")
            .filter(|list| list.as_array().is_some_and(|list| !list.is_empty()))
            .map(|list| strings(list, Some("reasoningEffort")))
            .filter(|efforts| !efforts.is_empty());
        let tiers = match (row.get("serviceTiers"), row.get("additionalSpeedTiers")) {
            (Some(modern), _) if modern.as_array().is_some_and(|l| !l.is_empty()) => {
                Some(strings(modern, Some("id")))
            }
            (_, Some(older)) if older.as_array().is_some_and(|l| !l.is_empty()) => {
                Some(strings(older, None))
            }
            // Listed, and empty: standard speed alone.
            (modern, older)
                if modern.is_some_and(Value::is_array) || older.is_some_and(Value::is_array) =>
            {
                Some(Vec::new())
            }
            _ => None,
        };
        Some(Self {
            id: id.to_owned(),
            is_default: row.get("isDefault").and_then(Value::as_bool) == Some(true),
            efforts,
            tiers,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The overrides a review mode sends, and the check of what a thread
    /// reports back, in the shapes Codex 0.172's app-server uses.
    #[test]
    fn a_review_mode_is_sent_and_checked_in_the_app_servers_words() {
        use crate::review_mode::ReviewMode;
        let overrides = |mode: ReviewMode| {
            let mut params = json!({"cwd": "/w"});
            AppServer::review_overrides(&mut params, mode.codex());
            params
        };
        assert_eq!(
            overrides(ReviewMode::Plan),
            json!({"cwd": "/w", "approvalPolicy": "on-request", "sandbox": "read-only", "approvalsReviewer": "user"})
        );
        assert_eq!(
            overrides(ReviewMode::Manual),
            json!({"cwd": "/w", "approvalPolicy": "untrusted", "sandbox": "workspace-write", "approvalsReviewer": "user"})
        );
        assert_eq!(
            overrides(ReviewMode::AcceptEdits),
            overrides(ReviewMode::Manual)
        );
        assert_eq!(
            overrides(ReviewMode::Auto),
            json!({"cwd": "/w", "approvalPolicy": "on-request", "sandbox": "workspace-write", "approvalsReviewer": "auto_review"})
        );
        // No mode asks Codex to stop asking or to drop its sandbox.
        for mode in ReviewMode::ALL {
            let sent = overrides(mode).to_string();
            assert!(
                !sent.contains("never") && !sent.contains("danger"),
                "{sent}"
            );
        }

        // What `thread/start` and `thread/resume` report.
        let reported = |policy: &str, sandbox: &str, reviewer: &str| {
            json!({
                "approvalPolicy": policy,
                "approvalsReviewer": reviewer,
                "sandbox": {"type": sandbox, "networkAccess": false},
                "thread": {"id": "t"}
            })
        };
        let warning = |effective: &Value, mode: ReviewMode| {
            AppServer::review_warning(effective, mode.codex())
        };
        let plan = reported("on-request", "readOnly", "user");
        let auto = reported("on-request", "workspaceWrite", "auto_review");
        assert_eq!(warning(&plan, ReviewMode::Plan), None);
        assert_eq!(warning(&auto, ReviewMode::Auto), None);
        let manual = reported("untrusted", "workspaceWrite", "user");
        assert_eq!(warning(&manual, ReviewMode::Manual), None);
        assert_eq!(warning(&manual, ReviewMode::AcceptEdits), None);
        // Working unasked inside the project is not manual.
        assert_eq!(
            warning(
                &reported("on-request", "workspaceWrite", "user"),
                ReviewMode::Manual
            )
            .as_deref(),
            Some(
                "Codex: review mode manual is not in force: approval policy on-request \
                 (wanted untrusted)"
            )
        );
        // A restored thread that came back without its sandbox.
        assert_eq!(
            warning(&plan, ReviewMode::Auto).as_deref(),
            Some(
                "Codex: review mode auto is not in force: sandbox readOnly (wanted \
                 workspaceWrite), reviewer user (wanted auto_review)"
            )
        );
        // A thread that skips review is never taken for one in a mode.
        let bypass = reported("never", "dangerFullAccess", "user");
        for mode in ReviewMode::ALL {
            let warned = warning(&bypass, mode).unwrap();
            assert!(warned.contains("approval policy never"), "{warned}");
            assert!(warned.contains("sandbox dangerFullAccess"), "{warned}");
        }
        assert!(
            warning(&json!({}), ReviewMode::Plan)
                .unwrap()
                .contains("unreported")
        );

        // A difference is a warning while the thread is still reviewed; a
        // thread with no review at all is refused.
        let checked = |effective: &Value, mode: ReviewMode| {
            AppServer::review_checked(effective, mode.codex()).map_err(|e| e.to_string())
        };
        assert_eq!(checked(&plan, ReviewMode::Plan), Ok(None));
        assert!(checked(&plan, ReviewMode::Auto).unwrap().is_some());
        assert!(checked(&json!({}), ReviewMode::Plan).unwrap().is_some());
        for mode in ReviewMode::ALL {
            for unreviewed in [
                reported("never", "readOnly", "user"),
                reported("on-request", "dangerFullAccess", "user"),
                reported("untrusted", "externalSandbox", "auto_review"),
                bypass.clone(),
            ] {
                let refused = checked(&unreviewed, mode).unwrap_err();
                assert!(refused.contains("skips review"), "{refused}");
            }
        }
    }

    #[test]
    fn a_model_list_row_gives_its_efforts_and_speed_tiers() {
        let row = json!({
            "id": "gpt-6-sol",
            "isDefault": true,
            "supportedReasoningEfforts": [
                {"reasoningEffort": "low", "description": "Fast"},
                {"reasoningEffort": "high"}
            ],
            "serviceTiers": [{"id": "priority", "name": "Fast"}]
        });
        assert_eq!(
            CodexModel::from_row(&row).unwrap(),
            CodexModel {
                id: "gpt-6-sol".into(),
                is_default: true,
                efforts: Some(vec!["low".into(), "high".into()]),
                tiers: Some(vec!["priority".into()]),
            }
        );
        // An older catalog's bare tier ids; an empty list is standard alone.
        let older = json!({"id": "a", "serviceTiers": [], "additionalSpeedTiers": ["fast"]});
        assert_eq!(
            CodexModel::from_row(&older).unwrap().tiers,
            Some(vec!["fast".into()])
        );
        let standard = json!({"id": "b", "serviceTiers": []});
        assert_eq!(CodexModel::from_row(&standard).unwrap().tiers, Some(vec![]));
        // Lists left out are unknown, not empty.
        let bare = CodexModel::from_row(&json!({"id": "c"})).unwrap();
        assert_eq!(
            (bare.efforts, bare.tiers, bare.is_default),
            (None, None, false)
        );
        assert!(CodexModel::from_row(&json!({"name": "no id"})).is_none());
    }

    /// npm's `codex.cmd` starts the platform package's `codex.exe`: that
    /// is the program. Any other path is kept as it is.
    #[cfg(windows)]
    #[test]
    fn an_npm_codex_cmd_resolves_to_its_codex_exe() {
        let npm = tempfile::tempdir().unwrap();
        let cmd = npm.path().join("codex.cmd");
        std::fs::write(&cmd, "@echo off\r\n").unwrap();
        assert_eq!(native_program(cmd.clone()), cmd, "no package beside it");
        let exe = npm.path().join(
            r"node_modules\@openai\codex\node_modules\@openai\codex-win32-x64\vendor\x86_64-pc-windows-msvc\bin\codex.exe",
        );
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "").unwrap();
        assert_eq!(native_program(cmd), exe);
        let direct = npm.path().join("codex.exe");
        assert_eq!(native_program(direct.clone()), direct);
        let c: ConfigFile = toml::from_str(&format!(
            "[codex]\nbin = '{}'\n",
            npm.path().join("codex.cmd").display()
        ))
        .unwrap();
        assert_eq!(
            c.codex.transport().unwrap(),
            Transport::Proxy { program: exe }
        );
    }

    #[test]
    fn config_and_transport() {
        let c: ConfigFile = toml::from_str("server_url = \"x\"\n").unwrap();
        // Windows resolves the default on PATH (`default_program`).
        #[cfg(unix)]
        assert_eq!(
            c.codex.transport().unwrap(),
            Transport::Proxy {
                program: "codex".into()
            }
        );
        #[cfg(windows)]
        assert!(matches!(
            c.codex.transport().unwrap(),
            Transport::Proxy { .. }
        ));
        let c: ConfigFile =
            toml::from_str("[codex]\nlisten = \"unix:///tmp/cx.sock\"\nbin = \"/opt/codex\"\n")
                .unwrap();
        assert_eq!(
            c.codex.transport().unwrap(),
            Transport::Unix("/tmp/cx.sock".into())
        );
        let bad = CodexConfig {
            listen: Some("ws://127.0.0.1:1".into()),
            ..Default::default()
        };
        assert!(bad.transport().is_err());
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            CodexConfig::load(&dir.path().join("none.toml")).unwrap(),
            CodexConfig::default()
        );
    }

    #[test]
    fn thread_states() {
        assert_eq!(
            ThreadState::parse(&json!({"type": "idle"})),
            ThreadState::Idle
        );
        assert_eq!(
            ThreadState::parse(&json!({"type": "active", "activeFlags": ["waitingOnApproval"]})),
            ThreadState::Active {
                flags: vec!["waitingOnApproval".into()]
            }
        );
        assert_eq!(
            ThreadState::parse(&json!({"type": "notLoaded"})),
            ThreadState::NotLoaded
        );
        assert!(matches!(
            CodexError::from_rpc("thread/read", "t", &json!({"code": -32600, "message": "thread not loaded: t"})),
            CodexError::NotLoaded(t) if t == "t"
        ));
    }
}
