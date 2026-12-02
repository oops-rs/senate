//! `terminal/*`: commands the agent runs through the client, each with its
//! output captured up to a byte limit (oldest bytes dropped first).

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{oneshot, watch};

use crate::fs::Workspace;
use crate::permission::Policy;
use crate::rpc::RpcError;

/// Without an `outputByteLimit`, keep this much.
const DEFAULT_LIMIT: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exit {
    pub code: Option<i32>,
    pub signal: Option<String>,
}

impl Exit {
    fn json(self) -> Value {
        json!({"exitCode": self.code, "signal": self.signal})
    }
}

#[derive(Default)]
struct Output {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Output {
    fn push(&mut self, chunk: &[u8], limit: usize) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > limit {
            let mut cut = self.bytes.len() - limit;
            // Keep the text valid: never start inside a UTF-8 sequence.
            while cut < self.bytes.len() && (self.bytes[cut] & 0b1100_0000) == 0b1000_0000 {
                cut += 1;
            }
            self.bytes.drain(..cut);
            self.truncated = true;
        }
    }
}

struct Running {
    output: Arc<Mutex<Output>>,
    exit: watch::Receiver<Option<Exit>>,
    kill: Option<oneshot::Sender<()>>,
}

/// The terminals one session has created and not released.
#[derive(Clone, Default)]
pub struct Terminals {
    next: Arc<Mutex<u64>>,
    running: Arc<Mutex<HashMap<String, Running>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn id_of(params: &Value) -> Result<String, RpcError> {
    params
        .get("terminalId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| RpcError::invalid_params("missing terminalId"))
}

fn unknown(id: &str) -> RpcError {
    RpcError::invalid_params(format!("unknown terminal {id}"))
}

#[cfg(unix)]
fn signal_name(status: std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    status.signal().map(|signal| match signal {
        1 => "SIGHUP".to_owned(),
        2 => "SIGINT".to_owned(),
        9 => "SIGKILL".to_owned(),
        15 => "SIGTERM".to_owned(),
        other => format!("signal {other}"),
    })
}

#[cfg(not(unix))]
fn signal_name(_: std::process::ExitStatus) -> Option<String> {
    None
}

impl Terminals {
    pub async fn create(
        &self,
        params: &Value,
        workspace: &Workspace,
        policy: &Policy,
    ) -> Result<Value, RpcError> {
        if !policy.may_run() {
            return Err(RpcError::new(
                -32003,
                "this session is read-only: the client runs no commands",
            ));
        }
        let command = params
            .get("command")
            .and_then(Value::as_str)
            .filter(|command| !command.trim().is_empty())
            .ok_or_else(|| RpcError::invalid_params("missing command"))?;
        let args: Vec<String> = params
            .get("args")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|arg| arg.as_str().map(str::to_owned))
            .collect();
        let cwd: PathBuf = match params.get("cwd").and_then(Value::as_str) {
            Some(cwd) => workspace.resolve(cwd, policy)?,
            None => workspace.root().to_path_buf(),
        };
        let limit = params
            .get("outputByteLimit")
            .and_then(Value::as_u64)
            .map_or(DEFAULT_LIMIT, |limit| limit as usize);
        // A command line without arguments is for the shell to split.
        let mut process = if args.is_empty() && command.contains(char::is_whitespace) {
            shell(command)
        } else {
            let mut process = Command::new(command);
            process.args(&args);
            process
        };
        process
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for variable in params
            .get("env")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let (Some(name), Some(value)) = (
                variable.get("name").and_then(Value::as_str),
                variable.get("value").and_then(Value::as_str),
            ) {
                process.env(name, value);
            }
        }
        let mut child = process
            .spawn()
            .map_err(|error| RpcError::new(-32002, format!("could not run {command}: {error}")))?;
        let output = Arc::new(Mutex::new(Output::default()));
        let readers = [
            child
                .stdout
                .take()
                .map(|out| Box::new(out) as Box<dyn AsyncRead + Unpin + Send>),
            child
                .stderr
                .take()
                .map(|err| Box::new(err) as Box<dyn AsyncRead + Unpin + Send>),
        ];
        let mut drains = Vec::new();
        for mut reader in readers.into_iter().flatten() {
            let output = output.clone();
            drains.push(tokio::spawn(async move {
                let mut buf = [0; 8192];
                while let Ok(n @ 1..) = reader.read(&mut buf).await {
                    lock(&output).push(&buf[..n], limit);
                }
            }));
        }
        let (exit_send, exit) = watch::channel(None);
        let (kill, killed) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let status = tokio::select! {
                status = child.wait() => status,
                _ = killed => {
                    let _ = child.start_kill();
                    child.wait().await
                }
            };
            // Report the exit only once its output is all in.
            for drain in drains {
                let _ = drain.await;
            }
            let exit = match status {
                Ok(status) => Exit {
                    code: status.code(),
                    signal: signal_name(status),
                },
                Err(_) => Exit {
                    code: None,
                    signal: None,
                },
            };
            let _ = exit_send.send(Some(exit));
        });
        let id = {
            let mut next = lock(&self.next);
            *next += 1;
            format!("term-{}", *next)
        };
        lock(&self.running).insert(
            id.clone(),
            Running {
                output,
                exit,
                kill: Some(kill),
            },
        );
        Ok(json!({ "terminalId": id }))
    }

    pub fn output(&self, params: &Value) -> Result<Value, RpcError> {
        let id = id_of(params)?;
        let running = lock(&self.running);
        let terminal = running.get(&id).ok_or_else(|| unknown(&id))?;
        let output = lock(&terminal.output);
        let exit = terminal.exit.borrow().clone();
        let mut reply = json!({
            "output": String::from_utf8_lossy(&output.bytes),
            "truncated": output.truncated,
        });
        if let Some(exit) = exit {
            reply["exitStatus"] = exit.json();
        }
        Ok(reply)
    }

    /// The text captured so far, for a front end showing an embedded terminal.
    pub fn snapshot(&self, id: &str) -> Option<(String, Option<Exit>)> {
        let running = lock(&self.running);
        let terminal = running.get(id)?;
        let output = lock(&terminal.output);
        Some((
            String::from_utf8_lossy(&output.bytes).into_owned(),
            terminal.exit.borrow().clone(),
        ))
    }

    /// Wait for the exit; runs as its own task so the session keeps going.
    pub async fn wait_for_exit(&self, params: &Value) -> Result<Value, RpcError> {
        let id = id_of(params)?;
        let mut exit = lock(&self.running)
            .get(&id)
            .ok_or_else(|| unknown(&id))?
            .exit
            .clone();
        let exit = exit
            .wait_for(Option::is_some)
            .await
            .map_err(|_| RpcError::internal("the terminal was released"))?
            .clone()
            .ok_or_else(|| RpcError::internal("no exit status"))?;
        Ok(exit.json())
    }

    pub fn kill(&self, params: &Value) -> Result<Value, RpcError> {
        let id = id_of(params)?;
        let mut running = lock(&self.running);
        let terminal = running.get_mut(&id).ok_or_else(|| unknown(&id))?;
        if let Some(kill) = terminal.kill.take() {
            let _ = kill.send(());
        }
        Ok(Value::Null)
    }

    /// Kill if still running, and forget it.
    pub fn release(&self, params: &Value) -> Result<Value, RpcError> {
        let id = id_of(params)?;
        let mut terminal = lock(&self.running)
            .remove(&id)
            .ok_or_else(|| unknown(&id))?;
        if let Some(kill) = terminal.kill.take() {
            let _ = kill.send(());
        }
        Ok(Value::Null)
    }

    /// Kill every terminal (the session is closing).
    pub fn release_all(&self) {
        for (_, mut terminal) in lock(&self.running).drain() {
            if let Some(kill) = terminal.kill.take() {
                let _ = kill.send(());
            }
        }
    }
}

#[cfg(unix)]
fn shell(command: &str) -> Command {
    let mut process = Command::new("/bin/sh");
    process.arg("-c").arg(command);
    process
}

#[cfg(windows)]
fn shell(command: &str) -> Command {
    let mut process = Command::new("cmd");
    process.arg("/C").arg(command);
    process
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::permission::PermissionMode;

    #[tokio::test]
    async fn output_is_captured_truncated_and_the_exit_reported() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(dir.path());
        let policy = Policy::new(PermissionMode::Ask);
        let terminals = Terminals::default();
        let created = terminals
            .create(
                &json!({"command": "printf", "args": ["héllo world"], "outputByteLimit": 6}),
                &workspace,
                &policy,
            )
            .await
            .unwrap();
        let id = json!({"terminalId": created["terminalId"]});
        let exit = terminals.wait_for_exit(&id).await.unwrap();
        assert_eq!(exit["exitCode"], 0);
        let output = terminals.output(&id).unwrap();
        assert_eq!(output["output"], " world");
        assert_eq!(output["truncated"], true);
        assert_eq!(output["exitStatus"]["exitCode"], 0);
        terminals.release(&id).unwrap();
        assert!(terminals.output(&id).is_err());
    }

    #[tokio::test]
    async fn a_shell_line_runs_in_the_workspace_and_kill_ends_it() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(dir.path());
        let policy = Policy::new(PermissionMode::AutoEdits);
        let terminals = Terminals::default();
        let created = terminals
            .create(&json!({"command": "pwd; echo $GREETING", "env": [{"name":"GREETING","value":"hi"}]}), &workspace, &policy)
            .await
            .unwrap();
        let id = json!({"terminalId": created["terminalId"]});
        terminals.wait_for_exit(&id).await.unwrap();
        let text = terminals.output(&id).unwrap()["output"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(text.contains(workspace.root().to_str().unwrap()), "{text}");
        assert!(text.ends_with("hi\n"), "{text}");

        let long = terminals
            .create(
                &json!({"command": "sleep", "args": ["30"]}),
                &workspace,
                &policy,
            )
            .await
            .unwrap();
        let id = json!({"terminalId": long["terminalId"]});
        terminals.kill(&id).unwrap();
        let exit = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            terminals.wait_for_exit(&id),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(exit["signal"], "SIGKILL");

        let refused = terminals
            .create(
                &json!({"command": "true"}),
                &workspace,
                &Policy::new(PermissionMode::ReadOnly),
            )
            .await;
        assert!(refused.is_err());
    }
}
