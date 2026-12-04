//! Best-effort runtime setup. Probe the same Codex home and program that the action targets.
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use senate_core::Locale;
use tokio::process::Command;
use tokio::time::timeout;

use crate::delivery::codex::{AppServer, CodexConfig, CodexError, Transport};

const PROBE: Duration = Duration::from_secs(5);
const ACTION: Duration = Duration::from_secs(30);
const RESTART: &str = "codex app-server daemon restart";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigUpdate {
    Unchanged,
    Changed,
    ForceRestart,
}

impl ConfigUpdate {
    pub(super) fn from_plan(changed: bool, force: bool) -> Self {
        match (changed, force) {
            (false, _) => Self::Unchanged,
            (true, false) => Self::Changed,
            (true, true) => Self::ForceRestart,
        }
    }
}

pub(crate) enum HarnessRuntime<'a> {
    None,
    Codex { home: Option<&'a Path> },
}

impl HarnessRuntime<'_> {
    pub(crate) fn for_service(program: &crate::service::AgentProgram) -> Self {
        match (program.name, &program.found) {
            (
                "codex",
                crate::service::Found::Configured(_) | crate::service::Found::Resolved(_),
            ) => Self::Codex { home: None },
            _ => Self::None,
        }
    }

    pub(crate) async fn ensure(
        &self,
        config: &Path,
        update: ConfigUpdate,
        apply: bool,
        l: Locale,
    ) -> Option<String> {
        let Self::Codex { home } = self else {
            return None;
        };
        let result = ensure_codex(config, *home, update, apply, l).await;
        result.unwrap_or_else(|error| {
            Some(l.pick(
                format!("警告：Codex 守护进程设置未完成：{error}"),
                format!("Warning: Codex daemon setup was incomplete: {error}"),
            ))
        })
    }
}

enum DaemonAction {
    None,
    Bootstrap,
    Restart,
    Defer,
}

async fn probe(
    transport: &Transport,
    home: Option<&Path>,
    update: ConfigUpdate,
    l: Locale,
) -> Result<DaemonAction, String> {
    let connection = timeout(
        PROBE,
        AppServer::connect_with_settings(transport, false, home),
    )
    .await
    .map_err(|_| CodexError::Timeout.to_string())?;
    let mut server = match connection {
        Err(CodexError::DaemonDown { .. }) => return Ok(DaemonAction::Bootstrap),
        Err(error) => return Err(error.to_string()),
        Ok(_) if update == ConfigUpdate::Unchanged => return Ok(DaemonAction::None),
        Ok(_) if update == ConfigUpdate::ForceRestart => return Ok(DaemonAction::Restart),
        Ok(server) => server,
    };
    let loaded = timeout(PROBE, server.has_loaded_threads())
        .await
        .unwrap_or(Err(CodexError::Timeout));
    match loaded {
        Ok(true) => Ok(DaemonAction::Defer),
        Ok(false) => Ok(DaemonAction::Restart),
        Err(error) => Err(l.pick(
            format!("无法确认共享 app-server 空闲：{error}。请在安全时运行 `{RESTART}`。"),
            format!("Could not verify the shared app-server is idle: {error}. Run `{RESTART}` when safe.")
        )),
    }
}

async fn ensure_codex(
    config: &Path,
    home: Option<&Path>,
    update: ConfigUpdate,
    apply: bool,
    l: Locale,
) -> Result<Option<String>, String> {
    let config = CodexConfig::load(config)?;
    let Transport::Proxy { program } = config.transport()? else {
        return Ok(None);
    };
    // Use the installer's filtered PATH (not a Windows shim from WSL).
    let program = if program.components().count() == 1 {
        super::find_on_path(program.to_str().unwrap_or_default())
            .map(crate::delivery::codex::native_program)
            .ok_or_else(|| {
                l.pick(
                    format!("找不到程序 {}", program.display()),
                    format!("cannot find executable {}", program.display()),
                )
            })?
    } else {
        program
    };
    let transport = Transport::Proxy {
        program: program.clone(),
    };
    let effective_home = match home {
        Some(home) => home.to_owned(),
        None => super::codex::home(None).map_err(|e| e.to_string())?,
    };
    let action = if matches!(effective_home.try_exists(), Ok(false)) {
        DaemonAction::Bootstrap
    } else {
        probe(&transport, home, update, l).await?
    };
    let message = match action {
        DaemonAction::None => return Ok(None),
        DaemonAction::Defer => l.pick(
            format!("警告：有 Codex 会话仍在使用共享 app-server。结束会话后运行 `{RESTART}`。"),
            format!("Warning: Codex has loaded sessions. After they close, run `{RESTART}`.")
        ),
        DaemonAction::Bootstrap if !apply => l.pick(
            "将运行 codex app-server daemon bootstrap，失败时改用 codex app-server daemon start。",
            "Would run codex app-server daemon bootstrap, falling back to codex app-server daemon start."
        ).into(),
        DaemonAction::Bootstrap => {
            if let Err(bootstrap) = daemon_command(&program, home, "bootstrap").await {
                daemon_command(&program, home, "start").await
                    .map_err(|start| format!("{bootstrap}\n{start}"))?;
            }
            l.pick("Codex 共享 app-server 已启动。", "Started the shared Codex app-server.").into()
        }
        DaemonAction::Restart if !apply => l.pick(
            format!("将运行 `{RESTART}`。"),
            format!("Would run `{RESTART}`."),
        ),
        DaemonAction::Restart => {
            daemon_command(&program, home, "restart").await?;
            l.pick("Codex 共享 app-server 已重启。", "Restarted the shared Codex app-server.").into()
        }
    };
    Ok(Some(message))
}

async fn daemon_command(program: &Path, home: Option<&Path>, verb: &str) -> Result<(), String> {
    let mut cmd = Command::new(program);
    cmd.args(["app-server", "daemon", verb])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if let Some(home) = home {
        cmd.env("CODEX_HOME", home);
    }
    let label = format!("{} app-server daemon {verb}", program.display());
    let output = timeout(ACTION, cmd.output())
        .await
        .map_err(|e| format!("{label}: {e}"))?
        .map_err(|e| format!("{label}: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "{label}: {} {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

/// Only a hosted launch explicitly using the managed shared daemon can start it.
pub(crate) async fn connect_hosted(
    transport: &Transport,
    experimental: bool,
    shared: bool,
    deadline: Duration,
    l: Locale,
) -> Result<AppServer, String> {
    let connect = || async {
        timeout(
            deadline,
            AppServer::connect_with_settings(transport, experimental, None),
        )
        .await
        .map_err(|_| CodexError::Timeout)?
    };
    match connect().await {
        Err(CodexError::DaemonDown {
            transport: Transport::Proxy { program },
        }) if shared => {
            let started = daemon_command(&program, None, "start").await;
            connect().await.map_err(|e| match started {
                Ok(()) => e.to_string(),
                Err(error) => l.pick(
                    format!("Codex 启动失败：{error}。重试连接：{e}"),
                    format!("Codex start failed: {error}. Reconnecting: {e}"),
                ),
            })
        }
        result => result.map_err(|e| e.to_string()),
    }
}
