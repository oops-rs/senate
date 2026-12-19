//! The session's transcript: one JSON record per finished message, thought,
//! tool call, tool result, plan or notice, appended as the agent reports
//! them. `crate::timeline` reads it back for `senate session history`, the
//! app's conversation view and the timeline watch, as it reads Claude's and
//! Codex's own transcripts.
//!
//! ```json
//! {"timestamp":"…","type":"user","text":"…","parts":{"origin":"person","start":0}}
//! {"timestamp":"…","type":"assistant","text":"…"}
//! {"timestamp":"…","type":"reasoning","text":"…"}
//! {"timestamp":"…","type":"tool_call","call":{…}}     // running
//! {"timestamp":"…","type":"tool_result","call":{…}}   // completed or failed
//! {"timestamp":"…","type":"turn_end"}              // close unfinished tools
//! {"timestamp":"…","type":"plan","entries":[…]}
//! {"timestamp":"…","type":"notice","level":"info","text":"…"}
//! ```

use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use agentamer::acp::{AcpEvent, NoticeLevel, StopReason, ToolStatus};
use serde_json::{Value, json};

/// Read checkpoint prefixes or the transcript tail without following links.
pub(super) fn excerpt(
    root: &Path,
    subdir: Option<&str>,
    name: &Path,
    tail: bool,
) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let root = root.canonicalize()?;
    #[cfg(unix)]
    let mut file = {
        use rustix::fs::{Mode, OFlags, open, openat};
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let mut dir = open(root, flags | OFlags::DIRECTORY, Mode::empty())?;
        if let Some(component) = subdir {
            dir = openat(dir, component, flags | OFlags::DIRECTORY, Mode::empty())?;
        }
        File::from(openat(dir, name, flags, Mode::empty())?)
    };
    #[cfg(not(unix))]
    let mut file = {
        let path = root.join(subdir.unwrap_or_default()).join(name);
        if path.canonicalize()? != path || !path.symlink_metadata()?.is_file() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        File::open(path)?
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let limit = if tail { 256 * 1024 } else { 16 * 1024 };
    let skip = tail && meta.len() > limit;
    if skip {
        file.seek(SeekFrom::Start(meta.len() - limit))?;
    }
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(if skip {
        text.split_once('\n')
            .map_or("", |(_, rest)| rest)
            .to_owned()
    } else {
        text.into_owned()
    })
}

/// The prompt starts after the adapter's optional context prefix. Keep
/// the exact accepted text for older readers. Only a host prompt can
/// contain deliveries, even if a person quotes an envelope verbatim.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Parts {
    pub start: usize,
    pub origin: agentamer::acp::PromptOrigin,
}

pub struct Transcript {
    path: PathBuf,
    file: Option<File>,
    /// A message or thought still streaming: its record type and text.
    open: Option<(&'static str, String)>,
    /// History `session/load` replays was recorded the first time.
    replaying: bool,
    tools_started: bool,
}

impl Transcript {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        use crate::fsmode::OpenOptionsExt;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true).mode(0o600);
        let file = crate::fsmode::no_follow(&mut options).open(path)?;
        anyhow::ensure!(file.metadata()?.is_file(), "expected a regular transcript");
        #[cfg(unix)]
        file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        Ok(Self {
            path: path.to_path_buf(),
            file: Some(file),
            open: None,
            replaying: false,
            tools_started: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn write(&mut self, mut record: Value) {
        record["timestamp"] = json!(chrono::Utc::now().to_rfc3339());
        let Some(file) = &mut self.file else { return };
        let mut line = record.to_string();
        line.push('\n');
        if let Err(error) = file.write_all(line.as_bytes()) {
            tracing::warn!(%error, path = %self.path.display(), "the ACP transcript is not being written");
            self.file = None;
        }
    }

    fn flush_open(&mut self) {
        if let Some((kind, text)) = self.open.take()
            && !text.trim().is_empty()
        {
            self.write(json!({"type": kind, "text": text}));
        }
    }

    fn stream(&mut self, kind: &'static str, chunk: &str) {
        match &mut self.open {
            Some((open, text)) if *open == kind => text.push_str(chunk),
            _ => {
                self.flush_open();
                self.open = Some((kind, chunk.to_owned()));
            }
        }
    }

    pub(super) fn prompt(&mut self, text: &str, parts: &Parts) {
        if !self.replaying {
            self.flush_open();
            self.write(json!({"type": "user", "text": text, "parts": parts}));
        }
    }

    fn finish_turn(&mut self) {
        self.flush_open();
        if std::mem::take(&mut self.tools_started) {
            self.write(json!({"type":"turn_end"}));
        }
    }

    pub fn record(&mut self, event: &AcpEvent) {
        match event {
            AcpEvent::Replaying => self.replaying = true,
            AcpEvent::Ready(_) => self.replaying = false,
            _ if self.replaying => {}
            AcpEvent::AgentMessage { text } => self.stream("assistant", text),
            AcpEvent::Thought { text } => self.stream("reasoning", text),
            AcpEvent::TurnStarted { text, origin, .. } => {
                self.prompt(
                    text,
                    &Parts {
                        start: 0,
                        origin: origin.clone(),
                    },
                );
            }
            AcpEvent::ToolCall(call) => {
                self.flush_open();
                let kind = if matches!(call.status, ToolStatus::Completed | ToolStatus::Failed) {
                    "tool_result"
                } else {
                    self.tools_started = true;
                    "tool_call"
                };
                self.write(json!({"type": kind, "call": call}));
            }
            AcpEvent::ToolCallUpdate(call)
                if matches!(call.status, ToolStatus::Completed | ToolStatus::Failed) =>
            {
                self.flush_open();
                self.write(json!({"type": "tool_result", "call": call}));
            }
            AcpEvent::Plan { entries } => {
                self.flush_open();
                self.write(json!({"type": "plan", "entries": entries}));
            }
            AcpEvent::TurnEnded {
                stop_reason, error, ..
            } => {
                self.finish_turn();
                if let Some(error) = error {
                    self.write(json!({"type": "notice", "level": "error", "text": error}));
                } else if *stop_reason == Some(StopReason::Cancelled) {
                    self.write(
                        json!({"type": "notice", "level": "warning", "text": "Turn interrupted"}),
                    );
                }
            }
            AcpEvent::Notice { level, text } => {
                self.flush_open();
                let level = match level {
                    NoticeLevel::Info => "info",
                    NoticeLevel::Warning => "warning",
                    NoticeLevel::Error => "error",
                };
                self.write(json!({"type": "notice", "level": level, "text": text}));
            }
            AcpEvent::Closed { .. } => self.finish_turn(),
            // Never persist raw Usage events into historical transcript JSONL.
            AcpEvent::Usage { .. } => {}
            _ => {}
        }
    }
}

impl Drop for Transcript {
    fn drop(&mut self) {
        self.finish_turn();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use agentamer::acp::{PromptOrigin, SessionInfo, ToolCall};

    #[cfg(unix)]
    #[test]
    fn transcript_rejects_symlinks_for_append_and_excerpt() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let target = home.path().join("target");
        let link = home.path().join("s.jsonl");
        std::fs::write(&target, "private")?;
        std::os::unix::fs::symlink(&target, &link)?;
        assert!(Transcript::open(&link).is_err());
        assert!(excerpt(home.path(), None, Path::new("s.jsonl"), true).is_err());
        assert_eq!(std::fs::read_to_string(target)?, "private");
        Ok(())
    }

    #[test]
    fn end_without_result_closes_the_original_tool_in_history() {
        use crate::ipc::{TimelineDirection, TimelineKind, TimelineToolStatus};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unfinished.jsonl");
        let mut t = Transcript::open(&path).unwrap();
        let call = ToolCall::parse(
            &json!({"toolCallId":"r","kind":"read","title":"inspect","status":"in_progress"}),
        )
        .unwrap();
        t.record(&AcpEvent::ToolCall(call));
        t.record(&AcpEvent::TurnEnded {
            turn: 1,
            stop_reason: Some(StopReason::EndTurn),
            error: None,
        });
        let mut reader =
            crate::timeline::Transcript::open(path, crate::session::Runtime::Acp).unwrap();
        let page = reader.page(TimelineDirection::Tail, None, 50).unwrap();
        assert_eq!(page.items.len(), 1);
        assert!(matches!(
            page.items[0].kind,
            TimelineKind::ToolCall {
                status: TimelineToolStatus::Failed,
                ..
            }
        ));
    }

    #[test]
    fn transcript_suppresses_replay_ignores_usage_and_keeps_historical_jsonl_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut t = Transcript::open(&path).unwrap();

        // Replay interval must write zero records.
        t.record(&AcpEvent::Replaying);
        t.record(&AcpEvent::UserMessage {
            text: "old user".into(),
        });
        t.record(&AcpEvent::AgentMessage {
            text: "old reply".into(),
        });
        t.record(&AcpEvent::Usage {
            size: 4096,
            used: 120,
        });
        t.record(&AcpEvent::Ready(SessionInfo {
            session_id: "s1".into(),
            loaded: true,
            ..Default::default()
        }));

        // Live usage must also write zero records.
        t.record(&AcpEvent::Usage {
            size: 4096,
            used: 250,
        });
        t.record(&AcpEvent::TurnStarted {
            turn: 1,
            origin: PromptOrigin::Host,
            text: "please inspect lib.rs".into(),
        });
        t.record(&AcpEvent::Thought {
            text: "thinking".into(),
        });
        t.record(&AcpEvent::AgentMessage {
            text: "done".into(),
        });
        let call = ToolCall::parse(&json!({
            "toolCallId": "tc-1",
            "title": "Read a.rs",
            "kind": "read",
            "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": "fn main() {}"}}]
        }))
        .unwrap();
        t.record(&AcpEvent::ToolCall(call));
        t.record(&AcpEvent::TurnEnded {
            turn: 1,
            stop_reason: Some(StopReason::EndTurn),
            error: None,
        });
        drop(t);

        let lines: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let kinds: Vec<&str> = lines.iter().filter_map(|v| v["type"].as_str()).collect();
        assert_eq!(kinds, vec!["user", "reasoning", "assistant", "tool_result"]);
        assert!(!lines.iter().any(|v| v.to_string().contains("old reply")));
        let mut reader =
            crate::timeline::Transcript::open(path, crate::session::Runtime::Acp).unwrap();
        let page = reader
            .page(crate::ipc::TimelineDirection::Tail, None, 50)
            .unwrap();
        assert_eq!(page.items.len(), 4);
    }
}
