//! Prompts snapshot the target. A relist, a changed approval or a removed
//! session cannot redirect the second key to a different request.
use super::*;
use crate::approvals::Decision;
use crate::ipc::{self, Request};
use anyhow::Context as _;
use senate_core::alias::AliasName;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    /// The graceful stop: checkpoint, then stop (`senate session stop`).
    Stop,
    /// Resume a paused or stopped session (`senate session resume`).
    Restore,
    Approve(Decision),
}

pub(super) enum Prompt {
    Stop(Session),
    Approve(Session),
}

impl Prompt {
    pub fn text(&self, locale: Locale) -> String {
        match self {
            Self::Stop(s) => locale.pick(
                format!("停止 {}（先留检查点）？ [y/N]", s.alias),
                format!("Stop {} (checkpoint first)? [y/N]", s.alias),
            ),
            Self::Approve(_) => locale
                .pick(
                    "1 本次允许 · 2 会话内允许 · d 拒绝 · Esc 取消",
                    "1 allow once · 2 allow for session · d deny · Esc cancel",
                )
                .into(),
        }
    }

    pub fn paint(&self, frame: &mut Frame, rows: u16, cols: u16, locale: Locale) {
        let Self::Approve(s) = self else {
            return;
        };
        let summary = match &s.approval {
            Some(Approval::Request { summary, .. }) => summary.as_str(),
            Some(Approval::Hosted(p)) => p
                .tool
                .as_deref()
                .unwrap_or_else(|| locale.pick("未说明工具", "Tool unspecified")),
            None => return,
        };
        let width = cols.min(80);
        let text = format!(
            "{} {}
{}",
            locale.pick("权限请求", "Permission request"),
            s.alias,
            summary
        );
        let height = u16::try_from(wrapped(&text, usize::from(width)).len()).unwrap_or(u16::MAX);
        frame.overlay = Some(frame.regions.len());
        paint_note(
            frame,
            finder::centred(rows, cols, height.max(2), width),
            &text,
        );
    }

    pub fn answer(self, key: Key) -> Option<Left> {
        match (self, key) {
            (Self::Stop(s), Key::Yes) => Some(Left::Control(s, Action::Stop)),
            (Self::Approve(s), Key::Digit(1)) => {
                Some(Left::Control(s, Action::Approve(Decision::Allow)))
            }
            (Self::Approve(s), Key::Digit(2)) => {
                Some(Left::Control(s, Action::Approve(Decision::AllowForSession)))
            }
            (Self::Approve(s), Key::Deny) => {
                Some(Left::Control(s, Action::Approve(Decision::Deny)))
            }
            _ => None,
        }
    }
}

pub async fn remote_request<T: serde::de::DeserializeOwned>(
    client: &crate::remote::Client,
    request: &Request,
) -> anyhow::Result<T> {
    // The CLI has no device-verification ceremony for Speaker-level calls.
    let reply = client
        .app_call(request, false, crate::host::REQUEST_TIMEOUT)
        .await?;
    if let Some(error) = reply.error {
        return Err(error.into());
    }
    anyhow::ensure!(reply.ok, "remote request failed");
    Ok(serde_json::from_value(reply.result.unwrap_or_default())?)
}

async fn request<T: serde::de::DeserializeOwned>(
    paths: &Paths,
    remote: Option<&crate::remote::Client>,
    req: &Request,
) -> anyhow::Result<T> {
    match remote {
        Some(client) => remote_request(client, req).await,
        None => Ok(ipc::request(
            &paths.socket(),
            req,
            Duration::from_secs(1),
            crate::host::REQUEST_TIMEOUT,
        )
        .await?),
    }
}

pub(super) async fn act(
    paths: &Paths,
    remote: Option<&crate::remote::Client>,
    s: &Session,
    action: Action,
) -> anyhow::Result<Option<String>> {
    // The remote daemon sees the paired device. Only the client can check
    // the originating process tree before using its operator grant.
    if remote.is_some() {
        crate::daemon::approval_guard::check_host_process_tree(crate::BridgeConfig::locale_at(
            &paths.config(),
        ))
        .await?;
    }
    let senator = AliasName::bare(s.primary.parse()?);
    let selector = || async {
        match remote {
            Some(_) => Ok(ipc::SessionSelector::default()),
            None => ipc::caller_selector(&paths.socket()).await,
        }
    };
    match action {
        Action::Restore if s.state == State::Paused => {
            let resumed: ipc::ResumeReply =
                request(paths, remote, &Request::Resume { senator }).await?;
            Ok(Some(
                resumed.session_id.context("missing resumed session ID")?,
            ))
        }
        Action::Restore => {
            let restored: ipc::SpawnReply = request(
                paths,
                remote,
                &Request::Restore {
                    senator,
                    session: selector().await?,
                    model: Default::default(),
                },
            )
            .await?;
            Ok(Some(restored.session_id))
        }
        Action::Stop => {
            // The graceful stop: a checkpoint first (up to its timeout),
            // so it runs behind the viewer, which relists as it ends.
            let paths = paths.clone();
            let remote = remote.cloned();
            tokio::spawn(async move {
                let stopped: anyhow::Result<ipc::PauseReply> = request(
                    &paths,
                    remote.as_ref(),
                    &Request::Pause {
                        senator,
                        force: false,
                        timeout_secs: None,
                    },
                )
                .await;
                if let Err(error) = stopped {
                    tracing::warn!(error = %format!("{error:#}"), "stopping a hosted session");
                }
            });
            Ok(None)
        }
        Action::Approve(decision) => {
            // Hosted Codex/ACP relay requests, like Claude terminal prompts,
            // are decided through ApproveSession so the daemon checks the host.
            let _: ipc::ApproveSessionReply = request(
                paths,
                remote,
                &Request::ApproveSession { senator, decision },
            )
            .await?;
            Ok(None)
        }
    }
}
