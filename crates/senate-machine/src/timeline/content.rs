//! Agentamer content reads. Claude is read only through Agentamer. Codex
//! and agy still read natively and select a projected row only when it
//! equals the native one. Select one event list before the reducer, never
//! merge two sets of effects.
use super::*;
#[cfg(feature = "timeline-content")]
use crate::context::{self, ResolvedSessionSource};
use agentamer::transcript::{
    Block, BothCursor, ContentCursor, ContentOrigin, ContentReader, ContentRecord, Diagnostic,
    Error, Kind, Limits, Role, Status, Transcript as Native,
};
use serde_json::json;

// Count actual selections in differential tests, so a native-only
// implementation cannot pass simply by returning the same items.
#[cfg(all(test, feature = "transcript-content"))]
thread_local! {
    pub(super) static OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static SELECTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(feature = "timeline-content")]
pub(super) fn open(home: &Path, session: &Session, file: (u64, u64)) -> Option<Native> {
    Native::open(resolve(home, session, file)?.source).ok()
}

/// Whether `file` is the session's own transcript in its authorized profile.
#[cfg(feature = "timeline-content")]
pub(super) fn authorized(home: &Path, session: &Session, file: (u64, u64)) -> bool {
    resolve(home, session, file).is_some()
}

#[cfg(feature = "timeline-content")]
fn resolve(
    home: &Path,
    session: &Session,
    file: (u64, u64),
) -> Option<Box<context::AuthorizedTranscriptSource>> {
    let enabled = match session.runtime {
        Runtime::Codex => cfg!(feature = "timeline-codex"),
        Runtime::Claude => true,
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

/// Transcripts Senate reads only through Agentamer.
pub(super) fn reads(runtime: Runtime) -> bool {
    runtime == Runtime::Claude
}

pub(super) struct Jsonl {
    reader: Native,
    /// Provider summaries at reasoning positions, for the person's Timeline.
    #[cfg(feature = "timeline-content")]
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
            #[cfg(feature = "timeline-content")]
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
        let source = agentamer::transcript::Source::claude(path);
        Ok(Some(Self::new(
            Native::open(source).map_err(io::Error::other)?,
        )))
    }

    #[cfg(feature = "timeline-content")]
    pub(super) fn open(
        home: &Path,
        session: &Session,
        file: (u64, u64),
        offset: u64,
    ) -> Option<Box<Self>> {
        // The authorized source already has expect_session, including
        // for resumes that skip the first identifying line.
        let mut jsonl = Self::new(open(home, session, file)?);
        if offset != 0 {
            jsonl.cursor = jsonl.view().at_line(offset, Limits::default()).ok()?;
        }
        Some(jsonl)
    }

    /// Show provider summaries. Call before the first read: the cursor is
    /// bound to the reasoning mode.
    #[cfg(feature = "timeline-content")]
    pub(super) fn show_summaries(&mut self) {
        self.summaries = true;
    }

    fn view(&self) -> ContentReader<'_> {
        #[cfg(feature = "timeline-content")]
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

    #[cfg(feature = "timeline-content")]
    fn row(&mut self, position: u64) -> Result<Vec<ContentRecord>, Error> {
        // A foreign Codex thread can leave a hole. Match by start byte,
        // never by event count. Skip records for malformed native lines.
        while self
            .records
            .front()
            .is_some_and(|r| r.event.position < position)
        {
            self.records.pop_front();
        }
        if self.records.is_empty() {
            let page = self.view().poll(&self.cursor, Limits::default())?;
            self.cursor = page.next;
            self.records = page
                .records
                .into_iter()
                .skip_while(|r| r.event.position < position)
                .collect();
        }
        let len = self
            .records
            .iter()
            .take_while(|r| r.event.position == position)
            .count();
        Ok(self.records.drain(..len).collect())
    }

    #[cfg(feature = "timeline-content")]
    pub(super) fn select(
        &mut self,
        position: u64,
        raw: &Value,
        codex: &mut codex::Context,
    ) -> Result<Vec<Event>, Error> {
        let row = self.row(position)?;
        Ok(select_row(raw, codex, &row))
    }
}

/// The events of one physical Claude record, in Agentamer's slots.
pub(super) fn row_events(runtime: Runtime, row: &[ContentRecord]) -> Vec<Event> {
    let cwd = row.iter().find_map(directory);
    row.iter()
        .filter(|r| !r.event.sidechain)
        .flat_map(|r| events(runtime, r, cwd.as_deref()))
        .collect()
}

#[cfg(feature = "timeline-content")]
fn select_row(raw: &Value, codex: &mut codex::Context, row: &[ContentRecord]) -> Vec<Event> {
    let runtime = Runtime::Codex;
    // Codex shows the selected child file: explicit foreign thread IDs
    // still go through native scope checks.
    let Some(first) = row.first() else {
        return native_events(runtime, raw, codex);
    };
    if row.len() == 1 && plain_message(raw, first) {
        #[cfg(all(test, feature = "transcript-content"))]
        SELECTED.set(SELECTED.get() + 1);
        return events(runtime, first, None);
    }
    // Complex rows can hide reasoning, mirror another event, or omit
    // tool fields. Compare the whole ordered row before touching pending
    // calls. Native decoding also maintains the Codex header and cwd.
    let fallback = native_events(runtime, raw, codex);
    let cwd = codex.cwd.as_deref();
    let mut projected = Vec::new();
    for record in row {
        if record.event.kind == Kind::Reasoning {
            projected.push(None);
        } else {
            projected.extend(events(runtime, record, cwd).into_iter().map(Some));
        }
    }
    align(projected, fallback, |event| {
        matches!(event, Event::Item(TimelineKind::Reasoning { .. }))
    })
}

#[cfg(feature = "timeline-content")]
// A placeholder occupies exactly one slot. Only the matching native
// slot can supply its text. Reject the entire row on an index mismatch.
fn align<T: PartialEq>(
    projected: Vec<Option<T>>,
    native: Vec<T>,
    hidden: impl Fn(&T) -> bool,
) -> Vec<T> {
    if projected.len() != native.len()
        || !projected
            .iter()
            .zip(&native)
            .all(|(candidate, item)| match candidate {
                Some(value) => value == item,
                None => hidden(item),
            })
    {
        return native;
    }
    #[cfg(all(test, feature = "transcript-content"))]
    SELECTED.set(SELECTED.get() + 1);
    projected
        .into_iter()
        .zip(native)
        .map(|(value, item)| value.unwrap_or(item))
        .collect()
}

#[cfg(feature = "timeline-content")]
// Direct cutover for ordinary single-text messages. Match the physical
// bytes' text and role too: a concurrent write between the two file reads
// must never substitute a different body, scope or injected context.
fn plain_message(raw: &Value, r: &ContentRecord) -> bool {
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
    let Kind::Message(role) = r.event.kind else {
        return false;
    };
    let p = &raw["payload"];
    raw["type"] == "response_item"
        && p["type"] == "message"
        && p["thread_id"].is_null()
        && match role {
            Role::User => p["role"] == "user" && single(&p["content"], "input_text"),
            Role::Assistant => p["role"] == "assistant" && single(&p["content"], "output_text"),
            _ => false,
        }
}

// One in-memory reader per Watch or active search source. Re-resolve
// authorization on each search slice, including retries after a reset.
#[cfg(feature = "timeline-content")]
pub(crate) struct AgyReader {
    registration: context::SessionIdentityBinding,
    file: context::TranscriptSourceIdentity,
    pub(super) native: Native,
}

#[cfg(feature = "timeline-content")]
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
            native: Native::open(source.source).ok()?,
        })
    }
}

// Follow the SQL snapshot's step order with one bounded page in memory.
// Content polls use another connection. Match by step index and compare
// every visible item against that snapshot before accepting a projection.
#[cfg(feature = "timeline-content")]
pub(super) struct Agy<'a> {
    reader: &'a Native,
    reverse: bool,
    cursor: Option<ContentCursor>,
    records: Vec<ContentRecord>,
    done: bool,
}

#[cfg(feature = "timeline-content")]
impl<'a> Agy<'a> {
    pub(super) fn new(reader: &'a Native, reverse: bool) -> Self {
        Self {
            reader,
            reverse,
            cursor: None,
            records: Vec::new(),
            done: false,
        }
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
            } else {
                reader.poll(self.cursor.get_or_insert_default(), limits)
            };
            let Ok(page) = page else {
                self.done = true;
                return;
            };
            self.records = page.records;
            self.cursor = if self.reverse {
                page.earlier
            } else {
                page.more.then_some(page.next)
            };
            self.done = self.cursor.is_none() || self.records.is_empty();
        }
        let start = self
            .records
            .partition_point(|r| r.event.position < position);
        let end = self
            .records
            .partition_point(|r| r.event.position <= position);
        project_agy(&self.records[start..end], items);
    }
}

#[cfg(feature = "timeline-content")]
pub(super) fn project_agy(records: &[ContentRecord], items: &mut Vec<TimelineItem>) {
    if let Some(projected) = agy_step(records) {
        // agy reserves slot zero for planner reasoning independently of
        // JSONL's optional placeholders. The visible reply starts at one.
        let reasoning = |item: &TimelineItem| matches!(item.kind, TimelineKind::Reasoning { .. });
        let slots = items.first().filter(|item| reasoning(item)).map(|_| None);
        let projected = slots
            .into_iter()
            .chain(projected.into_iter().map(Some))
            .collect();
        *items = align(projected, std::mem::take(items), reasoning);
    }
}

#[cfg(feature = "timeline-content")]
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
        } else if matches!(r.event.kind, Kind::Diagnostic(_)) && r.event.position % 2 == 0 {
            // A step the reader cannot decode, as the native reader shows it.
            vec![parse::notice("warning", "Unsupported Antigravity record")]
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

#[cfg(feature = "timeline-content")]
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
