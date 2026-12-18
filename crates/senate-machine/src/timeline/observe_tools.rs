//! Bounded tail of a session's transcript, read through Agentamer. Tool
//! previews use only the call's tool name and correlation key.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use agentamer::transcript::{
    ContentCursor, ContentOrigin, ContentRecord, Error as ContentError, Kind, Limits, Source,
    Transcript,
};

use crate::session::Runtime;

const LIMITS: Limits = Limits {
    records: 256,
    bytes: 256 * 1024,
    record_bytes: 256 * 1024,
};
const MAX_ID_BYTES: usize = 256;

pub(crate) struct Tail {
    path: PathBuf,
    reader: Transcript,
    cursor: ContentCursor,
}

pub(crate) struct Observation {
    pub call_id: String,
    pub kind: Option<String>,
    pub started: bool,
}

/// Resolve only the runtime-owned transcript namespace and filename for this native session.
pub(crate) fn verified_path(
    path: &Path,
    root: &Path,
    runtime: Runtime,
    id: &str,
) -> Option<PathBuf> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    let root = root.canonicalize().ok()?;
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let path = path.canonicalize().ok()?;
    if !path.starts_with(root) || path.extension()? != "jsonl" {
        return None;
    }
    let filename = path.file_stem()?.to_str()?;
    let owned_name = match runtime {
        Runtime::Claude => filename == id,
        Runtime::Codex => filename.strip_prefix("rollout-").is_some_and(|name| {
            name.strip_suffix(id)
                .is_some_and(|prefix| prefix.ends_with('-'))
        }),
        _ => false,
    };
    owned_name.then_some(path)
}

impl Tail {
    /// Start after the last complete record, pinned to the native session.
    pub(crate) fn open(
        path: PathBuf,
        runtime: Runtime,
        native_id: &str,
    ) -> Result<Self, ContentError> {
        let source = match runtime {
            Runtime::Codex => Source::codex(&path),
            _ => Source::claude(&path),
        };
        let reader = Transcript::open(source.expect_session(native_id))?;
        // A pinned Claude seek first finds the session's ID from the start of
        // the file, within one byte budget: give that probe the default one.
        let probe = Limits {
            bytes: Limits::default().bytes,
            ..LIMITS
        };
        let cursor = reader.content().at_end(probe)?;
        Ok(Self {
            path,
            reader,
            cursor,
        })
    }

    pub(crate) fn matches(&self, path: &Path) -> bool {
        self.path == path
    }

    /// Calls appended since the last read. A replaced or rewritten file, or a
    /// record from another session, is an error: the caller reopens at the
    /// new end.
    pub(crate) fn read(
        &mut self,
        native_session: &str,
        aliases: &BTreeMap<String, String>,
    ) -> Result<Vec<Observation>, ContentError> {
        let page = self.reader.content().poll(&self.cursor, LIMITS)?;
        self.cursor = page.next;
        Ok(page
            .records
            .iter()
            .filter_map(|record| observe(record, native_session, aliases))
            .collect())
    }
}

fn observe(
    record: &ContentRecord,
    native_session: &str,
    aliases: &BTreeMap<String, String>,
) -> Option<Observation> {
    let event = &record.event;
    let started = match event.kind {
        Kind::ToolCall => true,
        Kind::ToolResult => false,
        _ => return None,
    };
    let name = event.tool_name.as_deref();
    // A Codex web_search_call response item never records an output.
    let unfinished = record.origin == ContentOrigin::Native
        && event.runtime == agentamer::transcript::Runtime::Codex
        && name == Some("web_search");
    if event.sidechain || event.session_id.as_deref() != Some(native_session) || unfinished {
        return None;
    }
    let call_id = event
        .call_id
        .clone()
        .filter(|id| !id.is_empty() && id.len() <= MAX_ID_BYTES)?;
    Some(Observation {
        call_id,
        kind: started.then(|| kind(name, aliases)),
        started,
    })
}

fn kind(name: Option<&str>, aliases: &BTreeMap<String, String>) -> String {
    let name = name.unwrap_or("");
    if let Some((server, _)) = name
        .strip_prefix("mcp__")
        .and_then(|tail| tail.split_once("__"))
    {
        return aliases
            .get(server)
            .map_or_else(|| "other".into(), |alias| format!("mcp:{alias}"));
    }
    match name {
        "Bash" | "exec_command" | "local_shell" | "shell" | "run_command" => "command",
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" | "apply_patch" | "write_file" => "edit",
        "Read" | "read_file" => "read",
        "Grep" | "Glob" | "grep" | "search" | "list_files" => "search",
        "WebSearch" | "WebFetch" | "web_search" | "fetch" => "web",
        _ => "other",
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn appended(
        runtime: Runtime,
        first: &str,
        records: &[serde_json::Value],
    ) -> Result<Vec<Observation>, ContentError> {
        let aliases = BTreeMap::from([("private-server".into(), "directory".into())]);
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, "{first}").unwrap();
        let mut tail = Tail::open(file.path().to_owned(), runtime, "native").unwrap();
        for record in records {
            writeln!(file, "{record}").unwrap();
        }
        tail.read("native", &aliases)
    }

    #[test]
    fn only_runtime_call_types_and_configured_aliases_are_classified() {
        let user =
            serde_json::json!({"type":"user","sessionId":"native","message":{"content":"go"}});
        let calls = appended(
            Runtime::Claude,
            &user.to_string(),
            &[serde_json::json!({
                "type": "assistant",
                "sessionId": "native",
                "message": { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "call-a", "name": "Bash", "input": { "command": "secret-canary" } },
                    { "type": "tool_use", "id": "call-b", "name": "mcp__private-server__find", "input": { "path": "/private" } },
                    { "type": "tool_use", "id": "call-c", "name": "mcp__other__find", "input": {} },
                    { "type": "text", "text": "tool_use from terminal" }
                ] }
            })],
        )
        .unwrap();
        assert_eq!(
            calls
                .iter()
                .map(|row| row.kind.as_deref())
                .collect::<Vec<_>>(),
            [Some("command"), Some("mcp:directory"), Some("other")]
        );
        assert!(calls.iter().all(|row| row.started));
    }

    #[test]
    fn a_claude_tail_opens_past_a_long_prefix_without_a_session_id() -> Result<(), ContentError> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let pad = "x".repeat(1024);
        for _ in 0..(2 * LIMITS.bytes / pad.len()) {
            let row = serde_json::json!({"type":"file-history-snapshot","snapshot":{"pad":pad}});
            writeln!(file, "{row}").unwrap();
        }
        let user =
            serde_json::json!({"type":"user","sessionId":"native","message":{"content":"go"}});
        writeln!(file, "{user}").unwrap();
        let mut tail = Tail::open(file.path().to_owned(), Runtime::Claude, "native")?;
        assert!(tail.read("native", &BTreeMap::new())?.is_empty());
        Ok(())
    }

    #[test]
    fn a_tail_starts_at_demand_and_correlates_appended_records() -> Result<(), ContentError> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let meta = serde_json::json!({"type":"session_meta","payload":{"id":"native"}});
        writeln!(file, "{meta}").unwrap();
        assert!(Tail::open(file.path().to_owned(), Runtime::Codex, "other").is_err());
        let old = serde_json::json!({
            "type": "response_item", "payload": { "type": "function_call", "name": "Read", "call_id": "old" }
        });
        writeln!(file, "{old}").unwrap();
        let mut tail = Tail::open(file.path().to_owned(), Runtime::Codex, "native")?;
        assert!(tail.read("native", &BTreeMap::new())?.is_empty());
        for payload in [
            serde_json::json!({ "type": "function_call", "name": "Read", "call_id": "new", "arguments": "{}" }),
            serde_json::json!({ "type": "function_call_output", "call_id": "new", "output": "ok" }),
            serde_json::json!({ "type": "web_search_call", "id": "ws", "status": "completed" }),
            serde_json::json!({ "thread_id": "elsewhere", "type": "function_call", "call_id": "foreign", "name": "Read", "arguments": "{}" }),
        ] {
            writeln!(
                file,
                "{}",
                serde_json::json!({"type":"response_item","payload":payload})
            )
            .unwrap();
        }
        let calls = tail.read("native", &BTreeMap::new())?;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].call_id, calls[1].call_id);
        assert!(calls[0].started && !calls[1].started);
        assert!(tail.read("native", &BTreeMap::new())?.is_empty());
        Ok(())
    }

    #[test]
    fn claude_records_from_another_session_are_refused() {
        let user =
            serde_json::json!({"type":"user","sessionId":"native","message":{"content":"go"}});
        let calls = appended(
            Runtime::Claude,
            &user.to_string(),
            &[serde_json::json!({
                "sessionId":"foreign","type":"assistant","message":{"role":"assistant","content":[
                    {"type":"tool_use","id":"x","name":"Bash","input":{}}
                ]}
            })],
        );
        assert!(matches!(calls, Err(ContentError::SessionMismatch)));
    }

    #[test]
    fn rejects_other_roots_and_runtime_filenames() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("projects");
        std::fs::create_dir(&root)?;
        let good = root.join("native.jsonl");
        let foreign = directory.path().join("native.jsonl");
        std::fs::write(&good, "")?;
        std::fs::write(&foreign, "")?;
        assert!(verified_path(&good, &root, Runtime::Claude, "native").is_some());
        assert!(verified_path(&foreign, &root, Runtime::Claude, "native").is_none());
        assert!(verified_path(&good, &root, Runtime::Claude, "other").is_none());
        Ok(())
    }
}
