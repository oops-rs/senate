//! Staged physical content reads for the local person's Timeline. The native
//! stream owns the snapshot, hidden positions, tool state and search checkpoints.
//! Select one event list before the reducer, never merge two sets of effects.
use super::*;
use crate::context::{self, ResolvedSessionSource};
use agentamer::transcript::{
    Block, ContentCursor, ContentOrigin, ContentRecord, Kind, Limits, Role, Status,
    Transcript as Native,
};
use serde_json::json;

// Count actual selections in differential tests, so a native-only
// implementation cannot pass simply by returning the same items.
#[cfg(all(test, feature = "transcript-content"))]
thread_local! {
    pub(super) static AGY_READS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0,0)) };
    pub(super) static OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static SELECTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn open(home: &Path, session: &Session, file: (u64, u64)) -> Option<Native> {
    Native::open(resolve(home, session, file)?.source).ok()
}

fn resolve(
    home: &Path,
    session: &Session,
    file: (u64, u64),
) -> Option<Box<context::AuthorizedTranscriptSource>> {
    let enabled = match session.runtime {
        Runtime::Codex => cfg!(feature = "timeline-codex"),
        Runtime::Claude => cfg!(feature = "timeline-claude"),
        Runtime::Agy => cfg!(feature = "timeline-agy"),
        Runtime::Acp => false,
    };
    if !enabled {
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

pub(super) struct Jsonl {
    reader: Native,
    cursor: ContentCursor,
    records: Vec<ContentRecord>,
    next: usize,
    runtime: Runtime,
}

impl Jsonl {
    pub(super) fn open(home: &Path, session: &Session, file: (u64, u64)) -> Option<Box<Self>> {
        Some(Box::new(Self {
            reader: open(home, session, file)?,
            cursor: ContentCursor::default(),
            records: Vec::new(),
            next: 0,
            runtime: session.runtime,
        }))
    }

    fn row(&mut self, position: u64) -> Result<&[ContentRecord], agentamer::transcript::Error> {
        // A foreign Codex thread can leave a hole. Match by start byte,
        // never by event count. Skip records for malformed native lines.
        while self.next < self.records.len() && self.records[self.next].event.position < position {
            self.next += 1;
        }
        if self.next == self.records.len() {
            let page = self
                .reader
                .content()
                .poll(&self.cursor, Limits::default())?;
            self.cursor = page.next;
            self.records = page.records;
            self.next = self
                .records
                .partition_point(|r| r.event.position < position);
        }
        let start = self.next;
        while self.next < self.records.len() && self.records[self.next].event.position == position {
            self.next += 1;
        }
        Ok(&self.records[start..self.next])
    }

    pub(super) fn select(
        &mut self,
        position: u64,
        raw: &Value,
        codex: &mut codex::Context,
    ) -> Result<Vec<Event>, agentamer::transcript::Error> {
        let runtime = self.runtime;
        let row = self.row(position)?;
        let selected = select_row(runtime, raw, codex, row);
        if self.next == self.records.len() {
            // An idle Watch needs the continuation, not the last page's text.
            self.records.clear();
            self.next = 0;
        }
        Ok(selected)
    }
}

fn select_row(
    runtime: Runtime,
    raw: &Value,
    codex: &mut codex::Context,
    row: &[ContentRecord],
) -> Vec<Event> {
    let Some(first) = row
        .first()
        .filter(|r| runtime == Runtime::Codex || !r.event.sidechain)
    else {
        // Claude excludes sidechains. Codex shows the selected child file:
        // explicit foreign thread IDs still go through native scope checks.
        return native_events(runtime, raw, codex);
    };
    if row.len() == 1 && plain_message(runtime, raw, first) {
        #[cfg(all(test, feature = "transcript-content"))]
        SELECTED.set(SELECTED.get() + 1);
        return events(runtime, first, None);
    }
    // Complex rows can hide reasoning, mirror another event, or omit
    // tool fields. Compare the whole ordered row before touching pending
    // calls. Native decoding also maintains the Codex header and cwd.
    let fallback = native_events(runtime, raw, codex);
    let dir = directory(first);
    let cwd = if runtime == Runtime::Claude {
        dir.as_deref()
    } else {
        codex.cwd.as_deref()
    };
    let projected = row
        .iter()
        .flat_map(|r| events(runtime, r, cwd))
        .collect::<Vec<_>>();
    align(projected, fallback, |event| {
        matches!(event, Event::Item(TimelineKind::Reasoning { .. }))
    })
}

// Content omits reasoning. Preserve its exact native positions, including
// between blocks in the same row. A missing visible item invalidates the
// entire row before any pending tool or Timeline ordinal can change.
fn align<T: PartialEq>(projected: Vec<T>, native: Vec<T>, hidden: impl Fn(&T) -> bool) -> Vec<T> {
    if !projected
        .iter()
        .eq(native.iter().filter(|item| !hidden(item)))
    {
        return native;
    }
    #[cfg(all(test, feature = "transcript-content"))]
    SELECTED.set(SELECTED.get() + 1);
    if projected.len() == native.len() {
        return projected;
    }
    let mut visible = projected.into_iter();
    native
        .into_iter()
        .map(|item| {
            if hidden(&item) {
                item
            } else {
                visible.next().unwrap_or(item)
            }
        })
        .collect()
}

// Direct cutover for ordinary single-text messages. Match the physical
// bytes' text and role too: a concurrent write between the two file reads
// must never substitute a different body, scope or injected context.
fn plain_message(runtime: Runtime, raw: &Value, r: &ContentRecord) -> bool {
    let [Block::Text(text)] = r.blocks.as_slice() else {
        return false;
    };
    if r.origin != ContentOrigin::Native {
        return false;
    }
    let single = |parts: &Value, ty: &str| {
        matches!(parts.as_array().map(Vec::as_slice),
            Some([b]) if b["type"] == ty && b["text"].as_str() == Some(text))
    };
    match (runtime, r.event.kind) {
        (Runtime::Codex, Kind::Message(role)) => {
            let p = &raw["payload"];
            raw["type"] == "response_item"
                && p["type"] == "message"
                && p["thread_id"].is_null()
                && match role {
                    Role::User => p["role"] == "user" && single(&p["content"], "input_text"),
                    Role::Assistant => {
                        p["role"] == "assistant" && single(&p["content"], "output_text")
                    }
                    _ => false,
                }
        }
        (Runtime::Claude, Kind::Message(role)) if raw["isSidechain"] != true => {
            let body = &raw["message"]["content"];
            match role {
                Role::User => {
                    raw["type"] == "user"
                        && raw["isMeta"] != true
                        && raw["isVisibleInTranscriptOnly"] != true
                        && raw["isCompactSummary"] != true
                        && (body.as_str() == Some(text) || single(body, "text"))
                }
                Role::Assistant => raw["type"] == "assistant" && single(body, "text"),
                _ => false,
            }
        }
        _ => false,
    }
}

// One in-memory reader per Watch or active search source. Re-resolve
// authorization on each search slice, including retries after a reset.
pub(crate) struct AgyReader {
    registration: context::SessionIdentityBinding,
    file: context::TranscriptSourceIdentity,
    reader: Native,
    edge: Option<(i64, ContentCursor)>,
}

impl AgyReader {
    pub(super) fn authorized(
        home: &Path,
        session: &Session,
        file: (u64, u64),
        cached: Option<Self>,
    ) -> Option<Self> {
        let source = resolve(home, session, file)?;
        if let Some(cached) = cached
            && cached.registration == source.identity
            && cached.file.same_file_inode(&source.source_identity)
        {
            return Some(cached);
        }
        #[cfg(all(test, feature = "transcript-content"))]
        OPENS.set(OPENS.get() + 1);
        Some(Self {
            registration: source.identity,
            file: source.source_identity,
            reader: Native::open(source.source).ok()?,
            edge: None,
        })
    }

    pub(super) fn scan(&mut self, high: i64) -> Agy<'_> {
        let mut scan = Agy::new(&self.reader, false);
        scan.cursor = self
            .edge
            .take()
            .filter(|(idx, _)| *idx == high)
            .map(|(_, c)| c);
        // An index reopened from disk has only the native high-water
        // mark. Rejoin at the tail, never walk from row zero to catch up.
        scan.tail = high >= 0 && scan.cursor.is_none();
        scan
    }

    pub(super) fn resume(&mut self, high: i64, cursor: Option<ContentCursor>) {
        self.edge = cursor.map(|cursor| (high, cursor));
    }
}

// Follow the SQL snapshot's step order with one bounded page in memory.
// Content polls use another connection. Match by step index and compare
// every visible item against that snapshot before accepting a projection.
pub(super) struct Agy<'a> {
    reader: &'a Native,
    reverse: bool,
    tail: bool,
    cursor: Option<ContentCursor>,
    records: Vec<ContentRecord>,
    done: bool,
}

impl<'a> Agy<'a> {
    pub(super) fn new(reader: &'a Native, reverse: bool) -> Self {
        Self {
            reader,
            reverse,
            tail: false,
            cursor: None,
            records: Vec::new(),
            done: false,
        }
    }

    // Do not save a continuation that ran ahead of our SQL snapshot.
    pub(super) fn continuation(self, high: i64) -> Option<ContentCursor> {
        self.cursor.filter(|_| {
            self.records
                .last()
                .is_none_or(|r| r.event.position / 2 == high as u64)
        })
    }

    pub(super) fn project(&mut self, idx: i64, items: &mut Vec<TimelineItem>) {
        let position = idx as u64 * 2;
        let limits = Limits {
            records: 64,
            ..Default::default()
        };
        while !self.done
            && if self.reverse {
                self.records
                    .first()
                    .is_none_or(|r| r.event.position > position)
            } else {
                self.records
                    .last()
                    .is_none_or(|r| r.event.position < position)
            }
        {
            let reader = self.reader.content();
            let page = if self.reverse {
                match &self.cursor {
                    None => reader.latest(limits),
                    Some(edge) => reader.before(edge, limits),
                }
            } else if self.tail {
                reader.latest(limits)
            } else {
                reader.poll(self.cursor.get_or_insert_default(), limits)
            };
            let Ok(page) = page else {
                // An edge can become invalid when a pending step completes.
                // The native point reads own revisions. Rejoin on the next poll.
                self.cursor = None;
                self.done = true;
                return;
            };
            #[cfg(all(test, feature = "transcript-content"))]
            AGY_READS.set((AGY_READS.get().0 + page.records.len(), AGY_READS.get().1));
            self.records = page.records;
            self.done = self.records.is_empty()
                || if self.reverse {
                    page.earlier.is_none()
                } else {
                    !page.more
                };
            self.cursor = if self.reverse {
                page.earlier
            } else {
                Some(page.next)
            };
        }
        let start = self
            .records
            .partition_point(|r| r.event.position < position);
        let end = self
            .records
            .partition_point(|r| r.event.position <= position);
        if let Some(projected) = agy_step(&self.records[start..end]) {
            *items = align(projected, std::mem::take(items), |item| {
                matches!(item.kind, TimelineKind::Reasoning { .. })
            });
        }
    }
}

pub(super) fn agy_step(row: &[ContentRecord]) -> Option<Vec<TimelineItem>> {
    let mut items = Vec::new();
    let first = &row.first()?.event;
    let ts = first.timestamp.as_deref().and_then(|t| {
        let (sec, ns) = t.split_once('.')?;
        DateTime::from_timestamp(sec.parse().ok()?, ns.parse().ok()?)
    });
    let step = first.position / 2;
    let base = (step + 1).checked_mul(agy::SLOTS)?;
    for r in row {
        let slot = match r.event.kind {
            Kind::Message(Role::Assistant) => 1,
            Kind::TurnInterrupted => 2,
            Kind::ToolResult => continue, // part of the same committed row
            _ => 0,
        };
        let projected = if r.event.kind == Kind::ToolCall {
            agy_tool(step, r, row.get(1)).into_iter().collect()
        } else {
            events(Runtime::Agy, r, None)
        };
        for (i, event) in projected.into_iter().enumerate() {
            if let Event::Item(kind) = event {
                if slot + i as u64 >= agy::SLOTS {
                    return None;
                }
                let mut item = TimelineItem {
                    seq: base + slot + i as u64,
                    ts,
                    truncated: false,
                    kind,
                };
                parse::cap(&mut item);
                items.push(item);
            }
        }
    }
    Some(items)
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
        Kind::RuntimeError => {
            let Some(message) = r.blocks.iter().find_map(|b| match b {
                Block::Error(s) => Some(s),
                _ => None,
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
        Kind::ToolCall | Kind::ToolResult if notification => native_tool(r),
        Kind::ToolCall => {
            let (Some(id), Some(name)) = (&e.call_id, &e.tool_name) else {
                return vec![];
            };
            let raw = arguments(r).unwrap_or_default();
            let args = match serde_json::from_str(raw) {
                Ok(v) => v,
                Err(_) if name == "apply_patch" => codex::arguments(&json!({"input":raw}), name),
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
                    output: output(r).map(|s| {
                        if runtime == Runtime::Codex {
                            codex::shell_output(s)
                        } else {
                            s
                        }
                    }),
                    detail: None,
                },
            })
            .collect(),
        _ => vec![],
    }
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
    let args: Value = serde_json::from_str(arguments(call).unwrap_or_default()).unwrap_or_default();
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
        _ => return None,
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
