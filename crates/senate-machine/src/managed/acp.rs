use super::config::Acp;
use crate::daemon::managed_acp::{self, BridgeContext, Registration};
use agentamer::acp::{
    AcpCommand, AcpEvent, PermissionMode, PermissionOutcome, Policy, PromptOrigin, Resolver,
    SessionStart,
};
use anyhow::Context as _;
use async_trait::async_trait;
use senate_a2a::seat::TextAgent;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};

fn completed_turn(
    reason: Option<agentamer::acp::StopReason>,
    text: String,
) -> anyhow::Result<String> {
    anyhow::ensure!(
        reason == Some(agentamer::acp::StopReason::EndTurn) && !text.trim().is_empty(),
        "incomplete ACP turn ({reason:?})"
    );
    Ok(text)
}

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
    _registration: Option<Registration>,
    spawned: agentamer::acp::Spawned,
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
    fn policy_for(agent: &Acp, servers: &[serde_json::Value]) -> Policy {
        crate::acp::policy::senate_policy(
            PermissionMode::ReadOnly,
            agent.trust_senate_tools,
            servers,
            true,
        )
        .0
    }

    pub fn spawn(
        agent: &Acp,
        data_dir: &Path,
        bridge: Option<&BridgeContext>,
    ) -> anyhow::Result<(Self, Session)> {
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
        let (session_id, mcp_servers) = match bridge {
            Some(bridge) => {
                let session_id = managed_acp::new_session_id();
                let servers = vec![bridge.mcp_server_entry(&session_id)];
                (Some(session_id), servers)
            }
            None => (None, Vec::new()),
        };
        let canonical_cwd = cwd
            .canonicalize()
            .context("ACP working directory unavailable")?;
        let mut config = agentamer::acp::Config::new(canonical_cwd);
        config.policy = Self::policy_for(agent, &mcp_servers);
        config.read_files = false;
        config.write_files = false;
        config.terminal = false;
        config.session = SessionStart::New;
        config.mcp_servers = mcp_servers;
        config.client_name = "senated".into();
        config.client_version = env!("CARGO_PKG_VERSION").into();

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
        let registration = match (bridge, session_id) {
            (Some(bridge), Some(session_id)) => {
                match bridge.register(
                    session_id,
                    agent.seat.name.clone(),
                    agent.seat.committee.clone(),
                    config.cwd.clone(),
                    pid,
                ) {
                    Ok(registration) => Some(registration),
                    Err(error) => {
                        #[cfg(unix)]
                        if let Some(group) = group {
                            let _ = rustix::process::kill_process_group(
                                group,
                                rustix::process::Signal::KILL,
                            );
                        }
                        #[cfg(windows)]
                        let _ = job.terminate(1);
                        return Err(error).context("binding managed ACP seat process");
                    }
                }
            }
            _ => None,
        };
        let stdin = child.stdin.take().context("missing ACP stdin")?;
        let stdout = child.stdout.take().context("missing ACP stdout")?;
        let spawned = agentamer::acp::start(stdout, stdin, config, None);
        let (send, prompts) = mpsc::channel(1);
        Ok((
            Self {
                child,
                #[cfg(unix)]
                group,
                #[cfg(windows)]
                job,
                _registration: registration,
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
                    self.spawned
                        .handle
                        .prompt(prompt.text, PromptOrigin::Host)
                        .await
                        .map_err(|_| anyhow::anyhow!("ACP prompt refused"))?;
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
                    Some(AcpEvent::AgentMessage { text: chunk }) if active.is_some() => {
                        text.extend(chunk.chars().take(senate_a2a::seat::MAX_ANSWER_CHARS.saturating_sub(text.len())));
                    }
                    Some(AcpEvent::TurnEnded { error, stop_reason, .. }) => {
                        if let Some(answer) = active.take() {
                            let result = if error.is_some() {
                                Err(anyhow::anyhow!("ACP turn failed"))
                            } else {
                                completed_turn(stop_reason,std::mem::take(&mut text))
                            };
                            let _ = answer.send(result);
                        }
                    }
                    Some(AcpEvent::PermissionRequested { id, .. }) => {
                        let _ = self
                            .spawned
                            .handle
                            .resolve(id, PermissionOutcome::Cancelled, Resolver::Local)
                            .await;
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
        if tokio::time::timeout(Duration::from_secs(1), &mut self.spawned.task)
            .await
            .is_err()
        {
            self.spawned.task.abort();
            let _ = (&mut self.spawned.task).await;
        }
        self._registration = None;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::managed::config::Seat;
    use agentamer::acp::{PermissionRequest, Verdict};
    use serde_json::json;
    use std::path::PathBuf;

    #[test]
    fn incomplete_turns_cannot_complete_tasks() {
        use agentamer::acp::StopReason::*;
        for (stop, text) in [
            (Cancelled, ""),
            (MaxTokens, "partial"),
            (Refusal, "no"),
            (EndTurn, " "),
        ] {
            assert!(completed_turn(Some(stop), text.into()).is_err());
        }
        assert!(completed_turn(Some(EndTurn), "ok".into()).is_ok());
    }

    fn sample_acp(command: &str, args: Vec<String>, cwd: Option<PathBuf>) -> Acp {
        Acp {
            seat: Seat {
                name: "local-helper".parse().unwrap(),
                committee: "ops".parse().unwrap(),
                duty: Some("Local helper".into()),
                enabled: true,
                reconnect_backoff_secs: 1,
            },
            command: command.into(),
            args,
            cwd,
            env: BTreeMap::new(),
            env_passthrough: Vec::new(),
            trust_senate_tools: false,
        }
    }

    fn permission_request(kind: &str, title: &str) -> PermissionRequest {
        PermissionRequest::parse(&json!({
            "toolCall": {"toolCallId": "c", "title": title, "kind": kind},
            "options": [
                {"optionId": "once", "name": "Allow", "kind": "allow_once"},
                {"optionId": "no", "name": "Reject", "kind": "reject_once"}
            ]
        }))
        .unwrap()
    }

    fn selected(id: &str) -> Verdict {
        Verdict::Answer(PermissionOutcome::Selected {
            option_id: id.into(),
        })
    }

    #[test]
    fn policy_stays_read_only_and_only_trusts_senate_tools_when_opted_in_and_injected() {
        let read = permission_request("read", "Read lib.rs");
        let senate_tool = permission_request("other", "mcp__senate__whoami");
        let forbidden_managed_tool = permission_request("other", "mcp__senate__spawn");
        let lookalike = permission_request("other", "mcp__senatex__whoami");
        let edit = permission_request("edit", "Edit lib.rs");
        let exec = permission_request("execute", "senate: rm -rf /");

        let default_agent = sample_acp("goose", vec![], None);
        let default_policy = Driver::policy_for(&default_agent, &[json!({"name":"senate"})]);
        assert_eq!(default_policy.mode, PermissionMode::ReadOnly);
        assert_eq!(default_policy.decide(&read), selected("once"));
        assert_eq!(default_policy.decide(&senate_tool), selected("no"));
        assert_eq!(default_policy.decide(&lookalike), selected("no"));
        assert_eq!(default_policy.decide(&edit), selected("no"));
        assert_eq!(default_policy.decide(&exec), selected("no"));

        let mut opt_in_agent = default_agent;
        opt_in_agent.trust_senate_tools = true;

        // Without Senate MCP injected, opt-in still does not trust peer-claimed Senate tools.
        let uninjected_policy = Driver::policy_for(&opt_in_agent, &[]);
        assert_eq!(uninjected_policy.decide(&senate_tool), selected("no"));

        let opt_in_policy = Driver::policy_for(&opt_in_agent, &[json!({"name":"senate"})]);
        assert_eq!(opt_in_policy.mode, PermissionMode::ReadOnly);
        assert_eq!(opt_in_policy.decide(&read), selected("once"));
        assert_eq!(opt_in_policy.decide(&senate_tool), selected("no"));
        assert_eq!(
            opt_in_policy.decide(&forbidden_managed_tool),
            selected("no")
        );
        assert_eq!(opt_in_policy.decide(&lookalike), selected("no"));
        assert_eq!(opt_in_policy.decide(&edit), selected("no"));
        assert_eq!(opt_in_policy.decide(&exec), selected("no"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_mounts_bound_senate_mcp_propagates_confine_and_unregisters_on_stop() {
        use crate::ipc::SessionSelector;
        use crate::session::Runtime;
        use std::sync::Arc;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let script = dir.path().join("agent.sh");
        std::fs::write(
            &script,
            r#"
set -eu
echo "$$" > pid
while IFS= read -r frame; do
    case "$frame" in
        *initialize*)
            printf '%s\n' "$frame" > initialize.json
            result='{"protocolVersion":1,"agentCapabilities":{}}' ;;
        *session/new*)
            printf '%s\n' "$frame" > session_new.json
            result='{"sessionId":"fake"}' ;;
        *) continue ;;
    esac
    id=$(echo "$frame" | sed -E 's/.*"id":([0-9]+).*/\1/')
    echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$result}"
done
"#,
        )
        .unwrap();

        let registry = Arc::new(managed_acp::Registry::default());
        let bridge = BridgeContext::for_test(
            Arc::clone(&registry),
            PathBuf::from("/usr/local/bin/senate-test"),
            dir.path().join("senate-home"),
        );
        assert_eq!(
            bridge.mcp_server_entry_with_confine("acp:managed-1", Some("/tmp/box"))["env"],
            json!([
                {"name": crate::paths::HOME_ENV, "value": bridge.home},
                {"name": crate::testenv::CONFINE_ENV, "value": "/tmp/box"},
            ])
        );

        let agent = sample_acp(
            "/bin/sh",
            vec![script.to_string_lossy().into_owned()],
            Some(dir.path().to_path_buf()),
        );
        let (mut driver, _session) = Driver::spawn(&agent, dir.path(), Some(&bridge)).unwrap();
        driver.ready().await.unwrap();

        // Zero host services advertised on initialize.
        let init_frame: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("initialize.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            init_frame["params"]["clientCapabilities"],
            json!({
                "fs": {"readTextFile": false, "writeTextFile": false},
                "terminal": false,
            })
        );

        let frame: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("session_new.json")).unwrap(),
        )
        .unwrap();
        let servers = frame["params"]["mcpServers"].as_array().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["name"], "senate");
        assert_eq!(servers[0]["command"], "/usr/local/bin/senate-test");
        let args = servers[0]["args"].as_array().unwrap();
        assert_eq!(args.len(), 3);
        assert_eq!(args[0], "mcp");
        assert_eq!(args[1], "--acp-session");
        let session_id = args[2].as_str().unwrap();
        assert!(session_id.starts_with(managed_acp::SESSION_PREFIX));
        assert!(Runtime::Acp.native_id(session_id).is_some());
        let env_entries = servers[0]["env"].as_array().unwrap();
        assert_eq!(
            env_entries[0],
            json!({"name": crate::paths::HOME_ENV, "value": bridge.home})
        );

        let child_pid: u32 = std::fs::read_to_string(dir.path().join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let selector = SessionSelector {
            session_id: Some(session_id.to_owned()),
            claude_pid: None,
        };
        let registered = registry
            .session(&selector)
            .expect("managed ACP session registered");
        assert_eq!(registered.runtime, Runtime::Acp);
        assert_eq!(registered.agent.as_str(), "local-helper");
        assert_eq!(
            registered.committee().map(senate_core::CommitteeId::as_str),
            Some("ops")
        );
        assert!(registry.owns(session_id, child_pid));
        assert!(!registry.owns(session_id, std::process::id()));

        driver.stop().await;
        assert!(registry.session(&selector).is_none());
        assert!(!registry.owns(session_id, child_pid));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_driver_cancels_unanswered_permission_requests_and_denies_host_services() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let script = dir.path().join("agent_perm.sh");
        // In ReadOnly mode, a `read` tool offering ONLY `allow_always` (no `allow_once`)
        // forces `Policy::decide` to return `Verdict::Ask`, emitting `PermissionRequested`.
        // The driver must resolve it as `Cancelled` with `Resolver::Local` (not `Resolver::Policy`)
        // and refuse any `fs/read_text_file`, `fs/write_text_file`, or `terminal/create` RPC!
        std::fs::write(
            &script,
            r#"
set -eu
while IFS= read -r frame; do
    case "$frame" in
        *'"method":"initialize"'*)
            id=$(echo "$frame" | sed -E 's/.*"id":([0-9]+).*/\1/')
            echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":1,\"agentCapabilities\":{}}}" ;;
        *'"method":"session/new"'*)
            id=$(echo "$frame" | sed -E 's/.*"id":([0-9]+).*/\1/')
            echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"sessionId\":\"m1\"}}" ;;
        *'"method":"session/prompt"'*)
            prompt_id=$(echo "$frame" | sed -E 's/.*"id":([0-9]+).*/\1/')
            echo '{"jsonrpc":"2.0","id":501,"method":"session/request_permission","params":{"sessionId":"m1","toolCall":{"toolCallId":"t1","title":"Read secret","kind":"read"},"options":[{"optionId":"always","name":"Always","kind":"allow_always"}]}}'
            IFS= read -r perm_reply
            echo '{"jsonrpc":"2.0","id":502,"method":"fs/read_text_file","params":{"sessionId":"m1","path":"a.txt"}}'
            IFS= read -r fs_reply
            printf '%s\n' "$perm_reply" > perm_reply.json
            printf '%s\n' "$fs_reply" > fs_reply.json
            echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"m1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"handled"}}}}'
            echo "{\"jsonrpc\":\"2.0\",\"id\":$prompt_id,\"result\":{\"stopReason\":\"end_turn\"}}" ;;
    esac
done
"#,
        )
        .unwrap();

        let agent = sample_acp(
            "/bin/sh",
            vec![script.to_string_lossy().into_owned()],
            Some(dir.path().to_path_buf()),
        );
        let (mut driver, session) = Driver::spawn(&agent, dir.path(), None).unwrap();
        driver.ready().await.unwrap();
        let runner = tokio::spawn(async move {
            let _ = driver.run().await;
            driver.stop().await;
        });

        let answer = tokio::time::timeout(Duration::from_secs(5), session.prompt("hi".into()))
            .await
            .expect("managed prompt must not hang on PermissionRequested")
            .unwrap();
        assert_eq!(answer, "handled");
        drop(session);
        let _ = runner.await;

        let perm_reply: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("perm_reply.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(perm_reply["result"]["outcome"]["outcome"], "cancelled");

        let fs_reply: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("fs_reply.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(fs_reply["error"]["code"], -32601);
    }
}
