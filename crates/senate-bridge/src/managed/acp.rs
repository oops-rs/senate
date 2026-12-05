use super::config::Acp;
use anyhow::Context as _;
use async_trait::async_trait;
use senate_a2a::seat::TextAgent;
use senate_acp::{AcpCommand, AcpEvent, PermissionMode, Policy, PromptOrigin};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};

struct Prompt {
    text: String,
    answer: oneshot::Sender<anyhow::Result<String>>,
}

pub(super) struct Session {
    prompts: mpsc::Sender<Prompt>,
}

#[async_trait]
impl TextAgent for Session {
    async fn prompt(&self, text: String) -> anyhow::Result<String> {
        let (answer, result) = oneshot::channel();
        self.prompts
            .send(Prompt { text, answer })
            .await
            .map_err(|_| anyhow::anyhow!("ACP session closed"))?;
        result.await.context("ACP session closed")?
    }
}

pub(super) struct Driver {
    child: Child,
    #[cfg(unix)]
    group: Option<rustix::process::Pid>,
    #[cfg(windows)]
    job: std::sync::Arc<crate::win::JobObject>,
    spawned: senate_acp::Spawned,
    prompts: mpsc::Receiver<Prompt>,
}

// The lifetime of this driver bounds the process, including a failed handshake
// or an aborted daemon task, including ordinary child processes in its group.
impl Drop for Driver {
    fn drop(&mut self) {
        self.terminate();
        self.spawned.task.abort();
    }
}

impl Driver {
    pub fn spawn(agent: &Acp, data_dir: &Path) -> anyhow::Result<(Self, Session)> {
        let mut command = crate::acp::presets::command(&agent.command)
            .unwrap_or_else(|| vec![agent.command.clone()]);
        command.extend(agent.args.clone());
        let command = command.into_iter().map(OsString::from).collect::<Vec<_>>();
        let cwd = match &agent.cwd {
            Some(dir) => dir.clone(),
            None => {
                let dir = data_dir.join("managed").join(agent.seat.name.as_str());
                std::fs::create_dir_all(&dir)?;
                dir
            }
        };
        let config = senate_acp::Config {
            cwd: cwd
                .canonicalize()
                .context("ACP working directory unavailable")?,
            policy: Policy::new(PermissionMode::ReadOnly),
            client_name: "senated".into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
            mcp_servers: Vec::new(),
            resume: None,
        };
        let mut env = BTreeMap::new();
        for key in ["PATH", "SystemRoot"]
            .into_iter()
            .chain(agent.env_passthrough.iter().map(String::as_str))
        {
            if let Some(value) = std::env::var_os(key) {
                env.insert(OsString::from(key), value);
            }
        }
        env.extend(
            agent
                .env
                .iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v))),
        );
        let (program, args) = command.split_first().context("missing ACP program")?;
        #[cfg(target_os = "linux")]
        let mut launch = if crate::linux_scope::available() {
            let program = Path::new(program);
            let resolved = if program.components().count() > 1 {
                config.cwd.join(program).canonicalize()?
            } else {
                let path = env
                    .get(std::ffi::OsStr::new("PATH"))
                    .context("ACP search path unavailable")?;
                std::env::split_paths(path)
                    .map(|dir| config.cwd.join(dir).join(program))
                    .find(|path| crate::acp::presets::is_executable(path))
                    .context("ACP executable unavailable")?
                    .canonicalize()?
            };
            let group = senate_core::EventId::derived(
                0,
                &format!("managed:{}:{}", data_dir.display(), agent.seat.name),
            );
            crate::linux_scope::command(&resolved, &group)
        } else {
            Command::new(program)
        };
        #[cfg(not(target_os = "linux"))]
        let mut launch = Command::new(program);
        launch
            .args(args)
            .current_dir(&config.cwd)
            .env_clear()
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        launch.process_group(0);
        #[cfg(windows)]
        let job = {
            launch.creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED);
            crate::win_scope::managed_job()?
        };
        let mut child = launch.spawn()?;
        let pid = child.id().context("missing ACP pid")?;
        #[cfg(unix)]
        let group = rustix::process::Pid::from_raw(i32::try_from(pid)?);
        #[cfg(windows)]
        job.admit_suspended(pid)?;
        let stdin = child.stdin.take().context("missing ACP stdin")?;
        let stdout = child.stdout.take().context("missing ACP stdout")?;
        let spawned = senate_acp::start(stdout, stdin, config, None);
        let (send, prompts) = mpsc::channel(1);
        Ok((
            Self {
                child,
                #[cfg(unix)]
                group,
                #[cfg(windows)]
                job,
                spawned,
                prompts,
            },
            Session { prompts: send },
        ))
    }

    fn terminate(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self.group.take() {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        #[cfg(windows)]
        let _ = self.job.terminate(1);
    }

    pub async fn ready(&mut self) -> anyhow::Result<()> {
        loop {
            let event = tokio::select! {
                _ = self.child.wait() => break,
                event = self.spawned.events.recv() => match event { Some(event) => event, None => break },
            };
            match event {
                AcpEvent::Ready(_) => return Ok(()),
                AcpEvent::Closed { .. } => break,
                _ => {}
            }
        }
        anyhow::bail!("ACP session closed during initialization")
    }

    pub async fn run(&mut self) -> anyhow::Result<()> {
        let mut active: Option<oneshot::Sender<anyhow::Result<String>>> = None;
        let mut text = String::new();
        loop {
            tokio::select! {
                _ = self.child.wait() => anyhow::bail!("ACP process exited"),
                next = self.prompts.recv(), if active.is_none() => {
                    let Some(prompt) = next else { return Ok(()) };
                    if prompt.answer.is_closed() { continue; }
                    self.spawned.handle.prompt(prompt.text, PromptOrigin::Senate).await.map_err(|_| anyhow::anyhow!("ACP prompt refused"))?;
                    active = Some(prompt.answer);
                    text.clear();
                }
                // A timeout, takeover or shutdown drops this turn's receiver.
                // Retire the connection so a canceled turn cannot consume the next answer.
                () = async { if let Some(reply) = &mut active { reply.closed().await; } }, if active.is_some() => {
                    self.spawned.handle.send(AcpCommand::Cancel);
                    anyhow::bail!("ACP turn canceled")
                }
                event = self.spawned.events.recv() => match event {
                    None | Some(AcpEvent::Closed { .. }) => anyhow::bail!("ACP connection closed"),
                    Some(AcpEvent::AgentMessage {text: chunk}) if active.is_some() => {
                        text.extend(chunk.chars().take(senate_a2a::seat::MAX_ANSWER_CHARS.saturating_sub(text.len())));
                    }
                    Some(AcpEvent::TurnEnded {error, ..}) => {
                        if let Some(answer) = active.take() {
                            let result = if error.is_some() { Err(anyhow::anyhow!("ACP turn failed")) } else { Ok(std::mem::take(&mut text)) };
                            let _ = answer.send(result);
                        }
                    }
                    Some(AcpEvent::PermissionRequested {id, ..}) => {
                        self.spawned.handle.resolve(id, senate_acp::PermissionOutcome::Cancelled, senate_acp::Resolver::Policy).await;
                    }
                    _ => {}
                }
            }
        }
    }

    pub async fn stop(&mut self) {
        self.spawned.handle.send(AcpCommand::Shutdown);
        self.terminate();
        let _ = self.child.wait().await;
        self.spawned.task.abort();
        let _ = (&mut self.spawned.task).await;
    }
}
