//! Agentamer content reads. Claude, Codex and agy are read only through
//! Agentamer, projected into Senate's Timeline items before the reducer.
use super::*;
#[cfg(feature = "transcript-content")]
use crate::context::{self, ResolvedSessionSource};
use agentamer::transcript::{
    Block, BothCursor, ContentCursor, ContentOrigin, ContentReader, ContentRecord, Diagnostic,
    Error, Kind, Limits, Role, Status, Transcript as Native,
};
use serde_json::json;

#[cfg(feature = "transcript-content")]
pub(super) fn open(home: &Path, session: &Session, file: (u64, u64)) -> Option<Native> {
    Native::open(resolve(home, session, file)?.source).ok()
}

/// Whether `file` is the session's own transcript in its authorized profile.
#[cfg(feature = "transcript-content")]
pub(super) fn authorized(home: &Path, session: &Session, file: (u64, u64)) -> bool {
    resolve(home, session, file).is_some()
}

#[cfg(feature = "transcript-content")]
fn resolve(
    home: &Path,
    session: &Session,
    file: (u64, u64),
) -> Option<Box<context::AuthorizedTranscriptSource>> {
    if !reads(session.runtime) {
        return None;
    }
    let ResolvedSessionSource::Transcript(source) =
        context::resolve_authorized_source(home, session, None).ok()?
    else {
        return None;
    };
    let stamp = source.source_identity.main_stamp;
    if (stamp.device, stamp.inode) != file {
        return None;
    }
    Some(source)
}

/// Transcripts Senate reads only through Agentamer.
pub(super) fn reads(runtime: Runtime) -> bool {
    matches!(runtime, Runtime::Claude | Runtime::Codex)
}

pub(super) struct Jsonl {
    reader: Native,
    /// Provider summaries at reasoning positions, for the person's Timeline.
    #[cfg(feature = "transcript-content")]
    summaries: bool,
    cursor: ContentCursor,
    /// Joint continuation when usage is read in the same pass.
    both: Option<BothCursor>,
    records: VecDeque<ContentRecord>,
    drained: bool,
}

impl Jsonl {
    fn new(reader: Native) -> Box<Self> {
        Box::new(Self {
            reader,
            #[cfg(feature = "transcript-content")]
            summaries: false,
            cursor: ContentCursor::default(),
            both: None,
            records: VecDeque::new(),
            drained: false,
        })
    }

    /// The file a session's hook reported, without a session pin: Senate
    /// reaches what the native reader reached. Agentamer adopts the first
    /// session it reads and resets if another one follows.
    pub(super) fn at_path(path: &Path, runtime: Runtime) -> io::Result<Option<Box<Self>>> {
        if !reads(runtime) {
            return Ok(None);
        }
        let source = match runtime {
            Runtime::Codex => agentamer::transcript::Source::codex(path),
            _ => agentamer::transcript::Source::claude(path),
        };
        Ok(Some(Self::new(
            Native::open(source).map_err(io::Error::other)?,
        )))
    }

    /// The session's authorized source, pinned to the registered session.
    #[cfg(feature = "transcript-content")]
    pub(super) fn open(home: &Path, session: &Session, file: (u64, u64)) -> Option<Box<Self>> {
        Some(Self::new(open(home, session, file)?))
    }

    /// Show provider summaries. Call before the first read: the cursor is
    /// bound to the reasoning mode.
    #[cfg(feature = "transcript-content")]
    pub(super) fn show_summaries(&mut self) {
        self.summaries = true;
    }

    fn view(&self) -> ContentReader<'_> {
        #[cfg(feature = "transcript-content")]
        if self.summaries {
            return self.reader.content().reasoning_summaries();
        }
        self.reader.content().reasoning_placeholders()
    }

    /// Read usage in the same pass, from `cursor` or the beginning.
    pub(super) fn with_usage(&mut self, cursor: Option<BothCursor>) {
        self.both = Some(cursor.or_else(|| self.both.take()).unwrap_or_default());
    }

    pub(super) fn usage_cursor(&self) -> Option<BothCursor> {
        self.both.clone()
    }

    /// Start after the last complete line.
    pub(super) fn at_end(&mut self) -> Result<u64, Error> {
        self.cursor = self.view().at_end(Limits::default())?;
        Ok(self.cursor.line_boundary().unwrap_or(0))
    }

    /// The next physical record and the line boundary read so far. `None`
    /// ends a drain: the last page reached `until` or the end of the file.
    pub(super) fn pull(
        &mut self,
        until: u64,
        usage: &mut Option<Vec<crate::stats::Usage>>,
    ) -> Result<Option<(Vec<ContentRecord>, u64)>, Error> {
        while self.records.is_empty() {
            if std::mem::take(&mut self.drained) {
                return Ok(None);
            }
            // Stop near `until`, leaving room for one whole record.
            let room = until.saturating_sub(self.cursor.line_boundary().unwrap_or(0));
            let limits = Limits::default();
            let limits = Limits {
                bytes: usize::try_from(room)
                    .unwrap_or(usize::MAX)
                    .clamp(limits.record_bytes + 2, limits.bytes),
                ..limits
            };
            let page = match &self.both {
                Some(edge) => {
                    let page = self.view().poll_both(edge, limits)?;
                    if let Some(usage) = usage {
                        let events = page.metadata.events.iter();
                        usage.extend(events.filter_map(crate::stats::Usage::event));
                    }
                    self.both = Some(page.next);
                    page.content
                }
                None => self.view().poll(&self.cursor, limits)?,
            };
            self.drained = !page.more || page.next.line_boundary().is_some_and(|end| end >= until);
            self.cursor = page.next;
            self.records = page.records.into();
        }
        let position = self.records[0].event.position;
        let len = self
            .records
            .iter()
            .take_while(|r| r.event.position == position)
            .count();
        let boundary = self.cursor.line_boundary().unwrap_or(0);
        Ok(Some((self.records.drain(..len).collect(), boundary)))
    }
}

/// The events of one physical record, in Agentamer's slots.
pub(super) fn row_events(
    runtime: Runtime,
    row: &[ContentRecord],
    cwd: &mut Option<String>,
) -> Vec<Event> {
    let codex = runtime == Runtime::Codex;
    // Claude cwd applies to all blocks on one line. Codex cwd is inherited
    // from the most recent session header or turn context.
    if !codex {
        *cwd = row.iter().find_map(directory);
    } else if let Some(dir) = row
        .first()
        .filter(|r| {
            matches!(
                r.event.kind,
                Kind::SessionStarted | Kind::SessionResumed | Kind::Metadata
            )
        })
        .and_then(directory)
    {
        *cwd = Some(dir);
    }
    // Claude excludes sidechains. Codex shows the selected child file.
    row.iter()
        .filter(|r| codex || !r.event.sidechain)
        .flat_map(|r| events(runtime, r, cwd.as_deref()))
        .collect()
}

/// An agy time: decimal Unix seconds with nine fractional digits.
pub(super) fn agy_time(t: &str) -> Option<DateTime<Utc>> {
    let (sec, ns) = t.split_once('.')?;
    DateTime::from_timestamp(sec.parse().ok()?, ns.parse().ok()?)
}

/// One step's records as Timeline items, at the step's reserved slots.
pub(super) fn agy_step(row: &[ContentRecord]) -> Vec<TimelineItem> {
    let Some(first) = row.first().map(|r| &r.event) else {
        return Vec::new();
    };
    let ts = first.timestamp.as_deref().and_then(agy_time);
    let step = first.position / 2;
    let Some(base) = (step + 1).checked_mul(agy::SLOTS) else {
        return Vec::new();
    };
    let item = |slot: u64, kind| {
        let mut item = TimelineItem {
            seq: base + slot,
            ts,
            truncated: false,
            kind,
        };
        parse::cap(&mut item);
        item
    };
    let mut items = Vec::new();
    for r in row {
        let slot = match r.event.kind {
            Kind::Message(Role::Assistant) => 1,
            Kind::TurnInterrupted => 2,
            Kind::ToolResult => continue, // part of the same committed row
            _ => 0,
        };
        let projected = if r.event.kind == Kind::ToolCall {
            agy_tool(step, r, row.get(1)).into_iter().collect()
        } else if matches!(r.event.kind, Kind::Diagnostic(_)) && r.event.position % 2 == 0 {
            // A step the reader cannot decode.
            vec![parse::notice("warning", "Unsupported Antigravity record")]
        } else {
            events(Runtime::Agy, r, None)
        };
        for (i, event) in projected.into_iter().enumerate() {
            if let Event::Item(kind) = event {
                if slot + i as u64 >= agy::SLOTS {
                    let kind = TimelineKind::Notice {
                        level: "warning".into(),
                        text: "Unsupported Antigravity record".into(),
                    };
                    return vec![item(0, kind)];
                }
                items.push(item(slot + i as u64, kind));
            }
        }
    }
    items
}

pub(super) fn directory(r: &ContentRecord) -> Option<String> {
    r.blocks.iter().find_map(|b| match b {
        Block::WorkingDirectory(path) => Some(path.clone()),
        _ => None,
    })
}

fn arguments(r: &ContentRecord) -> Option<&str> {
    r.blocks.iter().find_map(|b| match b {
        Block::Arguments(s) => Some(s.as_str()),
        _ => None,
    })
}

fn failed(r: &ContentRecord) -> bool {
    matches!(r.event.status, Some(Status::Failure | Status::Interrupted))
}

fn output(r: &ContentRecord) -> Option<String> {
    let parts: Vec<_> = r
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::Output(v) | Block::Stderr(v) if !v.is_empty() => Some(v.as_str()),
            _ => None,
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

pub(super) fn events(runtime: Runtime, r: &ContentRecord, cwd: Option<&str>) -> Vec<Event> {
    let e = &r.event;
    let text = r.blocks.iter().filter_map(|b| match b {
        Block::Text(v) => Some(v.as_str()),
        _ => None,
    });
    let notification = r.origin == ContentOrigin::CodexNotification;
    match e.kind {
        // Both Claude summaries carry this role. Like the Timeline, show the
        // injected compact summary as a notice and hide the stored record.
        Kind::Message(Role::Summary) if r.origin == ContentOrigin::ClaudeCompactSummary => {
            vec![parse::notice("info", "Context compacted")]
        }
        Kind::Message(_) if notification => vec![], // response_item is authoritative
        Kind::Message(Role::User) => text.flat_map(parse::user_text).collect(),
        Kind::Message(Role::Assistant) => {
            let parts: Vec<_> = text.collect();
            if parts.is_empty() || (runtime == Runtime::Agy && parts[0].trim().is_empty()) {
                return vec![];
            }
            vec![Event::Item(TimelineKind::AssistantMessage {
                text: parts.join("\n"),
            })]
        }
        Kind::Message(_) if r.origin == ContentOrigin::ClaudeAttachment => {
            text.flat_map(parse::delivered_only).collect()
        }
        Kind::Message(Role::Injected) if runtime != Runtime::Codex => {
            text.flat_map(parse::delivered_only).collect()
        }
        Kind::Message(Role::System) if runtime == Runtime::Claude => {
            text.map(|v| parse::notice("info", v)).collect()
        }
        Kind::Compaction(_) => vec![parse::notice(
            "info",
            if runtime == Runtime::Agy {
                "Conversation compacted"
            } else {
                "Context compacted"
            },
        )],
        Kind::TurnInterrupted => vec![parse::notice("warning", "Turn interrupted")],
        // A slot with no provider summary stays hidden (`timeline::hidden`).
        Kind::Reasoning => vec![Event::Item(TimelineKind::Reasoning {
            text: r
                .blocks
                .iter()
                .filter_map(|b| match b {
                    Block::ReasoningSummary(v) => Some(v.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        })],
        Kind::RuntimeError => {
            let message = r.blocks.iter().find_map(|b| match b {
                Block::Error(s) => Some(s.clone()),
                _ => None,
            });
            // A Codex turn can end with an error that has no message.
            let Some(message) = message.or_else(|| {
                (runtime == Runtime::Codex).then(|| "Codex turn ended with an error".into())
            }) else {
                return vec![];
            };
            let class = r.blocks.iter().find_map(|b| match b {
                Block::ErrorClass(s) if runtime == Runtime::Codex => Some(s),
                _ => None,
            });
            vec![parse::notice(
                "error",
                class.map_or_else(|| message.clone(), |c| format!("[{c}] {message}")),
            )]
        }
        // A record past the size limit names its call at most. Close the
        // call it names, without output, rather than leave it running.
        Kind::Diagnostic(Diagnostic::Oversized) => {
            let Some(id) = &e.call_id else {
                return vec![];
            };
            let result = ToolResult {
                failed: false,
                output: None,
                exit_code: None,
                detail: None,
            };
            vec![match &e.tool_name {
                Some(name) => Event::Call {
                    id: id.clone(),
                    kind: parse::tool_kind(id, name, &Value::Null, cwd),
                    result: Some(result),
                },
                None => Event::Result {
                    id: id.clone(),
                    result,
                },
            }]
        }
        Kind::ToolCall | Kind::ToolResult if notification => native_tool(r),
        Kind::ToolCall => {
            let (Some(id), Some(name)) = (&e.call_id, &e.tool_name) else {
                return vec![];
            };
            let raw = arguments(r).unwrap_or_default();
            let args = match serde_json::from_str(raw) {
                Ok(v) => v,
                Err(_) if name == "apply_patch" => patch_arguments(r, raw),
                Err(_) => Value::Null,
            };
            vec![parse::todo(name, &args).unwrap_or_else(|| parse::tool(id, name, &args, cwd))]
        }
        Kind::ToolResult => e
            .call_id
            .iter()
            .map(|id| Event::Result {
                id: id.clone(),
                result: ToolResult {
                    failed: failed(r),
                    exit_code: e.exit_code.map(i64::from),
                    output: if runtime == Runtime::Codex {
                        r.codex_shell_output().map(String::from)
                    } else {
                        output(r)
                    },
                    detail: None,
                },
            })
            .collect(),
        _ => vec![],
    }
}

/// A freeform patch is not JSON: Agentamer reports its files as ordered
/// `Diff` paths, the first of which names the call.
fn patch_arguments(r: &ContentRecord, patch: &str) -> Value {
    let path = r.blocks.iter().find_map(|b| match b {
        Block::Diff {
            path: Some(path), ..
        } => Some(path.as_str()),
        _ => None,
    });
    json!({"path": path, "patch": patch})
}

fn native_tool(r: &ContentRecord) -> Vec<Event> {
    let e = &r.event;
    let Some(id) = &e.call_id else { return vec![] };
    let complete = e.kind == Kind::ToolResult;
    let status = if failed(r) {
        TimelineToolStatus::Failed
    } else {
        TimelineToolStatus::Completed
    };
    match e.tool_name.as_deref() {
        Some("exec_command") => {
            let key = format!("command:{id}");
            let command = r
                .blocks
                .iter()
                .find_map(|b| match b {
                    Block::Command(cmd) => Some(
                        serde_json::from_str::<Vec<String>>(cmd)
                            .map_or_else(|_| cmd.clone(), |parts| parts.join(" ")),
                    ),
                    _ => None,
                })
                .unwrap_or_default();
            vec![Event::Call {
                kind: parse::tool_kind(
                    &key,
                    "exec_command",
                    &json!({"command":command}),
                    directory(r).as_deref(),
                ),
                id: key,
                result: complete.then(|| ToolResult {
                    failed: failed(r),
                    output: output(r),
                    exit_code: e.exit_code.map(i64::from),
                    detail: None,
                }),
            }]
        }
        Some("apply_patch") if complete => r
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Diff {
                    path: Some(path),
                    patch,
                    ..
                } => Some((path, patch)),
                _ => None,
            })
            .enumerate()
            .map(|(i, (path, patch))| {
                Event::Item(TimelineKind::ToolCall {
                    name: "apply_patch".into(),
                    call_id: format!("file_change:{id}:{i}"),
                    status,
                    output: None,
                    detail: TimelineToolDetail::Edit {
                        path: path.clone(),
                        unified_diff: patch.clone(),
                        old: None,
                        new: None,
                    },
                })
            })
            .collect(),
        _ => vec![],
    }
}

fn agy_tool(step: u64, call: &ContentRecord, result: Option<&ContentRecord>) -> Option<Event> {
    let name = call.event.tool_name.as_deref()?;
    let raw = arguments(call).unwrap_or_default();
    let args: Value = serde_json::from_str(raw).unwrap_or_default();
    if let Some(todo) = parse::todo(name, &args) {
        return Some(todo);
    }
    let mut output = result.and_then(output);
    let path = || parse::string(&args, &["Path"]).unwrap_or_default();
    let detail = match name {
        "run_command" => TimelineToolDetail::Shell {
            command: call
                .blocks
                .iter()
                .find_map(|b| match b {
                    Block::Command(s) => Some(s.clone()),
                    _ => None,
                })
                .or_else(|| parse::string(&args, &["CommandLine"]))
                .unwrap_or_default(),
            // The typed RunCommand cwd wins over the requested one.
            cwd: directory(call).or_else(|| parse::string(&args, &["Cwd"])),
            exit_code: result.and_then(|r| r.event.exit_code).map(i64::from),
            output: output.take(),
        },
        "edit_file" => TimelineToolDetail::Edit {
            path: path(),
            unified_diff: None,
            old: parse::string(&args, &["Target"]),
            new: parse::string(&args, &["Replacement"]),
        },
        "read_file" => TimelineToolDetail::Read { path: path() },
        "write_file" => TimelineToolDetail::Write { path: path() },
        "search_web" | "search_directory" | "grep_search" => TimelineToolDetail::Search {
            query: parse::string(&args, &["query", "Query"]).unwrap_or_default(),
        },
        "read_url_content" | "fetch_url" => TimelineToolDetail::Fetch {
            url: parse::string(&args, &["URL", "url"]).unwrap_or_default(),
        },
        "invoke_subagent" => TimelineToolDetail::SubAgent {
            description: parse::string(&args, &["Prompt", "Role"]).unwrap_or_default(),
        },
        _ => TimelineToolDetail::Other {
            summary: if raw.is_empty() { name } else { raw }.into(),
        },
    };
    Some(Event::Item(TimelineKind::ToolCall {
        call_id: call
            .event
            .call_id
            .clone()
            .unwrap_or_else(|| format!("agy-step:{step}")),
        name: name.into(),
        status: match result {
            None => TimelineToolStatus::Running,
            Some(r) if failed(r) => TimelineToolStatus::Failed,
            _ => TimelineToolStatus::Completed,
        },
        detail,
        output,
    }))
}
