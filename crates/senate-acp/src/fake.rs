//! A scripted ACP agent for tests: deterministic replies chosen by the
//! prompt's first word. Unit tests run it over an in-memory pipe; the
//! end-to-end suite runs it as a process (`senate-fake-acp`).
//!
//! | prompt | the agent |
//! | --- | --- |
//! | `hello …` | thinks, answers `Hello from fake-acp.` with a plan |
//! | `permit <kind>` | asks permission for a `<kind>` tool, reports the outcome |
//! | `files <name>` | writes, then reads `<cwd>/<name>` through the client |
//! | `run <command>` | runs a command through `terminal/*` and reports its output |
//! | `edit <name>` | reports a tool call with a diff for `<name>` |
//! | `wait` | waits for `session/cancel`, then ends cancelled |
//! | anything else | echoes `echo: <prompt>` |
//!
//! `session/load` replays every user prompt and reply of the session.
//! `FAKE_ACP_NO_LOAD=1` turns off `loadSession`.

use std::collections::HashMap;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

pub struct FakeOptions {
    pub load_session: bool,
}

impl Default for FakeOptions {
    fn default() -> Self {
        Self { load_session: true }
    }
}

struct Agent<R, W> {
    lines: tokio::io::Lines<BufReader<R>>,
    out: W,
    next: u64,
    cwd: String,
    /// (role, text) per session, for `session/load`.
    history: HashMap<String, Vec<(String, String)>>,
    options: FakeOptions,
    /// Messages read while waiting for a specific answer.
    backlog: Vec<Value>,
}

/// Serve one client until it closes the connection.
pub async fn serve<R, W>(reader: R, writer: W, options: FakeOptions) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut agent = Agent {
        lines: BufReader::new(reader).lines(),
        out: writer,
        next: 100,
        cwd: String::new(),
        history: HashMap::new(),
        options,
        backlog: Vec::new(),
    };
    while let Some(message) = agent.read().await? {
        agent.handle(message).await?;
    }
    Ok(())
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Agent<R, W> {
    async fn read(&mut self) -> anyhow::Result<Option<Value>> {
        if !self.backlog.is_empty() {
            return Ok(Some(self.backlog.remove(0)));
        }
        loop {
            let Some(line) = self.lines.next_line().await? else {
                return Ok(None);
            };
            if let Ok(value) = serde_json::from_str(&line) {
                return Ok(Some(value));
            }
        }
    }

    async fn write(&mut self, value: Value) -> anyhow::Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        self.out.write_all(&bytes).await?;
        self.out.flush().await?;
        Ok(())
    }

    async fn update(&mut self, session: &str, update: Value) -> anyhow::Result<()> {
        self.write(json!({"jsonrpc":"2.0","method":"session/update",
            "params":{"sessionId": session, "update": update}}))
            .await
    }

    async fn say(&mut self, session: &str, text: &str) -> anyhow::Result<()> {
        self.history
            .entry(session.to_owned())
            .or_default()
            .push(("agent".into(), text.into()));
        self.update(
            session,
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}),
        )
        .await
    }

    /// Ask the client and wait for its answer, keeping other messages.
    async fn ask(&mut self, method: &str, params: Value) -> anyhow::Result<Value> {
        self.next += 1;
        let id = self.next;
        self.write(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        loop {
            let Some(line) = self.lines.next_line().await? else {
                anyhow::bail!("the client closed while {method} was waiting");
            };
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if message.get("method").is_none() && message["id"] == id {
                return Ok(message);
            }
            self.backlog.push(message);
        }
    }

    async fn respond(&mut self, id: &Value, result: Value) -> anyhow::Result<()> {
        self.write(json!({"jsonrpc":"2.0","id":id,"result":result}))
            .await
    }

    async fn handle(&mut self, message: Value) -> anyhow::Result<()> {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let params = &message["params"];
        match message["method"].as_str().unwrap_or_default() {
            "initialize" => {
                self.respond(
                    &id,
                    json!({"protocolVersion": 1,
                        "agentCapabilities": {"loadSession": self.options.load_session},
                        "agentInfo": {"name": "fake-acp", "version": "1.0"},
                        "authMethods": []}),
                )
                .await
            }
            "session/new" => {
                self.cwd = params["cwd"].as_str().unwrap_or_default().to_owned();
                let session = format!("fake-{}", self.history.len() + 1);
                self.history.insert(session.clone(), Vec::new());
                self.respond(&id, json!({"sessionId": session,
                    "modes": {"currentModeId": "code", "availableModes": [
                        {"id": "code", "name": "Code"}, {"id": "plan", "name": "Plan"}]},
                    "configOptions": [{"id": "model", "name": "Model", "type": "select",
                        "currentValue": "fast", "options": [
                            {"value": "fast", "name": "Fast"}, {"value": "deep", "name": "Deep"}]}]}))
                    .await?;
                self.update(
                    &session,
                    json!({"sessionUpdate": "available_commands_update",
                    "availableCommands": [{"name": "review", "description": "Review the diff"}]}),
                )
                .await
            }
            "session/load" => {
                self.cwd = params["cwd"].as_str().unwrap_or_default().to_owned();
                let session = params["sessionId"].as_str().unwrap_or_default().to_owned();
                // A real agent keeps history on disk; this one remembers
                // nothing across processes, so it says what it would replay.
                let replay = self
                    .history
                    .get(&session)
                    .cloned()
                    .unwrap_or_else(|| vec![("agent".into(), format!("(replayed {session})"))]);
                for (role, text) in replay {
                    let kind = if role == "user" {
                        "user_message_chunk"
                    } else {
                        "agent_message_chunk"
                    };
                    self.update(
                        &session,
                        json!({"sessionUpdate": kind,
                        "content": {"type": "text", "text": text}}),
                    )
                    .await?;
                }
                self.history.entry(session).or_default();
                self.respond(&id, json!({})).await
            }
            "session/set_mode" => {
                let session = params["sessionId"].as_str().unwrap_or_default().to_owned();
                let mode = params["modeId"].clone();
                self.respond(&id, json!({})).await?;
                self.update(
                    &session,
                    json!({"sessionUpdate":"current_mode_update","currentModeId": mode}),
                )
                .await
            }
            "session/set_config_option" => {
                let value = params["value"].clone();
                self.respond(
                    &id,
                    json!({"configOptions": [{"id": "model", "name": "Model",
                    "type": "select", "currentValue": value, "options": [
                        {"value": "fast", "name": "Fast"}, {"value": "deep", "name": "Deep"}]}]}),
                )
                .await
            }
            "session/prompt" => self.prompt(&id, params).await,
            _ if !id.is_null() => {
                self.write(json!({"jsonrpc":"2.0","id":id,
                    "error":{"code":-32601,"message":"method not found"}}))
                    .await
            }
            _ => Ok(()),
        }
    }

    async fn prompt(&mut self, id: &Value, params: &Value) -> anyhow::Result<()> {
        let session = params["sessionId"].as_str().unwrap_or_default().to_owned();
        let text: String = params["prompt"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        self.history
            .entry(session.clone())
            .or_default()
            .push(("user".into(), text.clone()));
        // A Senate delivery wraps the message in context, its body lines
        // behind `│` and the bridge's hints behind `↳`: the last line
        // naming a command is the command, else the last that is no hint.
        const COMMANDS: [&str; 6] = ["hello", "permit", "files", "run", "edit", "wait"];
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.starts_with('↳'))
            .map(|line| line.trim_start_matches('│').trim())
            .filter(|line| !line.is_empty())
            .collect();
        let command = lines
            .iter()
            .rev()
            .find(|line| COMMANDS.contains(&line.split(' ').next().unwrap_or_default()))
            .or(lines.last())
            .copied()
            .unwrap_or_default()
            .to_owned();
        let (word, rest) = command.split_once(' ').unwrap_or((&command, ""));
        let mut stop = "end_turn";
        match word {
            "hello" => {
                self.update(
                    &session,
                    json!({"sessionUpdate":"agent_thought_chunk",
                    "content":{"type":"text","text":"Thinking about a greeting."}}),
                )
                .await?;
                self.update(
                    &session,
                    json!({"sessionUpdate":"plan","entries":[
                    {"content":"Greet","priority":"high","status":"completed"},
                    {"content":"Wait","priority":"low","status":"pending"}]}),
                )
                .await?;
                self.say(&session, "Hello ").await?;
                self.say(&session, "from fake-acp.").await?;
            }
            "permit" => {
                let kind = if rest.is_empty() { "execute" } else { rest };
                self.update(
                    &session,
                    json!({"sessionUpdate":"tool_call","toolCallId":"perm-1",
                    "title": format!("{kind} something"), "kind": kind, "status":"pending",
                    "rawInput": {"what": kind}}),
                )
                .await?;
                let answer = self
                    .ask(
                        "session/request_permission",
                        json!({"sessionId": session,
                        "toolCall": {"toolCallId":"perm-1","title": format!("{kind} something"),
                            "kind": kind, "rawInput": {"what": kind}},
                        "options": [
                            {"optionId":"allow","name":"Allow once","kind":"allow_once"},
                            {"optionId":"always","name":"Always allow","kind":"allow_always"},
                            {"optionId":"reject","name":"Reject","kind":"reject_once"}]}),
                    )
                    .await?;
                let outcome = &answer["result"]["outcome"];
                let said = match outcome["outcome"].as_str() {
                    Some("selected") => format!(
                        "permission: {}",
                        outcome["optionId"].as_str().unwrap_or("?")
                    ),
                    _ => "permission: cancelled".to_owned(),
                };
                let status = if said == "permission: allow" || said == "permission: always" {
                    "completed"
                } else {
                    "failed"
                };
                self.update(
                    &session,
                    json!({"sessionUpdate":"tool_call_update","toolCallId":"perm-1",
                    "status": status}),
                )
                .await?;
                self.say(&session, &said).await?;
                if said == "permission: cancelled" {
                    stop = "cancelled";
                }
            }
            "files" => {
                let path = format!(
                    "{}/{}",
                    self.cwd,
                    if rest.is_empty() { "fake.txt" } else { rest }
                );
                let wrote = self
                    .ask(
                        "fs/write_text_file",
                        json!({"sessionId": session, "path": path,
                        "content": "written by fake-acp\n"}),
                    )
                    .await?;
                let read = self
                    .ask(
                        "fs/read_text_file",
                        json!({"sessionId": session, "path": path}),
                    )
                    .await?;
                let said = match (wrote.get("error"), read["result"]["content"].as_str()) {
                    (None, Some(content)) => format!("read back: {}", content.trim()),
                    (Some(error), _) => format!(
                        "write refused: {}",
                        error["message"].as_str().unwrap_or("?")
                    ),
                    (None, None) => "read failed".to_owned(),
                };
                self.say(&session, &said).await?;
            }
            "run" => {
                let created = self
                    .ask(
                        "terminal/create",
                        json!({"sessionId": session,
                        "command": if rest.is_empty() { "echo hi" } else { rest }}),
                    )
                    .await?;
                let said = match created["result"]["terminalId"].as_str() {
                    Some(terminal) => {
                        let terminal = terminal.to_owned();
                        self.update(
                            &session,
                            json!({"sessionUpdate":"tool_call","toolCallId":"run-1",
                            "title": rest, "kind":"execute","status":"in_progress",
                            "content":[{"type":"terminal","terminalId": terminal}]}),
                        )
                        .await?;
                        let exit = self
                            .ask(
                                "terminal/wait_for_exit",
                                json!({"sessionId": session, "terminalId": terminal}),
                            )
                            .await?;
                        let output = self
                            .ask(
                                "terminal/output",
                                json!({"sessionId": session, "terminalId": terminal}),
                            )
                            .await?;
                        self.ask(
                            "terminal/release",
                            json!({"sessionId": session, "terminalId": terminal}),
                        )
                        .await?;
                        let text = output["result"]["output"]
                            .as_str()
                            .unwrap_or_default()
                            .trim()
                            .to_owned();
                        self.update(&session, json!({"sessionUpdate":"tool_call_update","toolCallId":"run-1",
                            "status":"completed","rawOutput":{"exitCode": exit["result"]["exitCode"]},
                            "content":[{"type":"content","content":{"type":"text","text": text}}]}))
                            .await?;
                        format!("ran: {text} (exit {})", exit["result"]["exitCode"])
                    }
                    None => format!(
                        "run refused: {}",
                        created["error"]["message"].as_str().unwrap_or("?")
                    ),
                };
                self.say(&session, &said).await?;
            }
            "edit" => {
                let path = format!(
                    "{}/{}",
                    self.cwd,
                    if rest.is_empty() { "lib.rs" } else { rest }
                );
                self.update(
                    &session,
                    json!({"sessionUpdate":"tool_call","toolCallId":"edit-1",
                    "title": format!("Edit {rest}"), "kind":"edit","status":"in_progress",
                    "locations":[{"path": path, "line": 1}]}),
                )
                .await?;
                self.update(
                    &session,
                    json!({"sessionUpdate":"tool_call_update","toolCallId":"edit-1",
                    "status":"completed","content":[{"type":"diff","path": path,
                        "oldText":"fn old() {}\n","newText":"fn new() {}\n"}]}),
                )
                .await?;
                self.say(&session, "edited").await?;
            }
            "wait" => {
                self.say(&session, "waiting…").await?;
                loop {
                    let Some(message) = self.read().await? else {
                        return Ok(());
                    };
                    if message["method"] == "session/cancel" {
                        stop = "cancelled";
                        break;
                    }
                    Box::pin(self.handle(message)).await?;
                }
            }
            _ => {
                self.say(&session, &format!("echo: {command}")).await?;
            }
        }
        self.respond(id, json!({"stopReason": stop})).await
    }
}
