//! Private replay of small, authorized fixtures. No production consumer, IPC,
//! durable cursor or accounting side effects. Content positions are physical
//! evidence, never Timeline sequence numbers or proof of delivery.
use super::*;
use crate::context::{self, AuthorizedTranscriptSource, ResolvedSessionSource};
use agentamer::transcript::{
    Block, ContentCursor, ContentOrigin, ContentPage, ContentRecord, Error, Kind, Limits, Role,
    Status, Transcript as Native,
};

pub(super) struct Shadow {
    source: Box<AuthorizedTranscriptSource>,
    live: ContentCursor,
    fold: Reducer,
    cwd: Option<String>,
    /// Agy steps rechecked on each poll. Any width but two needs fresh cursors.
    pub agy_window: usize,
    pub items: BTreeMap<u64, TimelineItem>,
}

impl Shadow {
    fn resolve(f: &Fixture) -> Result<Box<AuthorizedTranscriptSource>, Error> {
        match context::resolve_authorized_source(f.home.path(), &f.session, None) {
            Ok(ResolvedSessionSource::Transcript(source)) => Ok(source),
            _ => Err(Error::InvalidSource),
        }
    }

    pub fn open(f: &Fixture) -> Result<Self, Error> {
        Ok(Self {
            source: Self::resolve(f)?,
            live: ContentCursor::default(),
            fold: Reducer::default(),
            cwd: None,
            agy_window: 2,
            items: BTreeMap::new(),
        })
    }

    // Check the trusted registration again at every boundary, even when a
    // cursor could still be read by another incarnation of the same session.
    pub fn reader(&self, f: &Fixture) -> Result<Native, Error> {
        let current = Self::resolve(f)?;
        if current.identity != self.source.identity
            || !current
                .source_identity
                .same_file_inode(&self.source.source_identity)
        {
            return Err(Error::Reset);
        }
        Native::open(current.source.agy_step_window(self.agy_window))
    }

    fn check(&self, page: &ContentPage) -> Result<(), Error> {
        if page.next.session_id() != self.source.identity.native_session_id.as_deref() {
            return Err(Error::SessionMismatch);
        }
        Ok(())
    }

    // On a discontinuity discard the entire view including unresolved calls.
    // Rebuilding requires a new authorized source, never a cursor splice.
    pub fn refresh(&mut self, f: &Fixture, limits: Limits) -> Result<bool, Error> {
        let result = self.drain(f, limits);
        if matches!(
            result,
            Err(Error::Reset | Error::SessionMismatch | Error::InvalidSource)
        ) {
            self.live = ContentCursor::default();
            self.items.clear();
            self.fold = Reducer::default();
            self.cwd = None;
        }
        result
    }

    fn drain(&mut self, f: &Fixture, limits: Limits) -> Result<bool, Error> {
        loop {
            let page = self.reader(f)?.content().poll(&self.live, limits)?;
            self.check(&page)?;
            self.apply(&page.records);
            self.live = page.next;
            if !page.more {
                return Ok(page.pending);
            }
        }
    }

    // A result on the newest page may complete a much earlier call. Rebuild
    // in source order, and retain only the latest page's forward continuation.
    pub fn reverse(f: &Fixture, limits: Limits) -> Result<Self, Error> {
        let mut view = Self::open(f)?;
        let latest = view.reader(f)?.content().latest(limits)?;
        view.check(&latest)?;
        view.live = latest.next;
        let mut earlier = latest.earlier;
        let mut pages = vec![latest.records];
        while let Some(edge) = earlier {
            let page = view.reader(f)?.content().before(&edge, limits)?;
            view.check(&page)?;
            pages.push(page.records);
            earlier = page.earlier;
        }
        for page in pages.into_iter().rev() {
            view.apply(&page);
        }
        Ok(view)
    }

    // An explicit Claude leaf is a separate experiment from today's
    // non-sidechain Timeline. Never infer that leaf from time or file order.
    pub fn branch(f: &Fixture, leaf: &str) -> Result<Vec<TimelineItem>, Error> {
        let mut view = Self::open(f)?;
        let mut rows = HashMap::new();
        let mut cursor = ContentCursor::default();
        loop {
            let limits = Limits {
                records: 1,
                ..Default::default()
            };
            let page = view.reader(f)?.content().poll(&cursor, limits)?;
            view.check(&page)?;
            if let Some(first) = page.records.first()
                && !first.event.sidechain
                && let Some(id) = first.event.native_id.clone()
                && rows.insert(id, page.records).is_some()
            {
                return Err(Error::Unsupported);
            }
            cursor = page.next;
            if !page.more {
                break;
            }
        }
        let mut branch = Vec::new();
        let mut next = Some(leaf.to_owned());
        while let Some(id) = next {
            let row = rows.remove(&id).ok_or(Error::Unsupported)?;
            next = row[0].event.parent_id.clone();
            branch.push(row);
        }
        for row in branch.into_iter().rev() {
            view.apply(&row);
        }
        Ok(view.items.into_values().collect())
    }

    fn apply(&mut self, records: &[ContentRecord]) {
        let runtime = self.source.identity.runtime;
        for row in records.chunk_by(|a, b| a.event.position == b.event.position) {
            let first = &row[0];
            if first.event.sidechain {
                continue;
            }
            if runtime == Runtime::Agy {
                self.agy_step(row);
                continue;
            }
            // Claude cwd applies to all blocks on one line. Codex cwd is
            // inherited from the most recent session header or turn context.
            if runtime == Runtime::Claude
                || matches!(
                    first.event.kind,
                    Kind::SessionStarted | Kind::SessionResumed | Kind::Metadata
                )
            {
                let cwd = directory(first);
                if runtime == Runtime::Claude || cwd.is_some() {
                    self.cwd = cwd;
                }
            }
            for r in row {
                let ts = r.event.timestamp.as_deref().and_then(|v| v.parse().ok());
                for event in events(runtime, r, self.cwd.as_deref()) {
                    if let Some(change) = self.fold.apply(event, ts) {
                        self.items.insert(change.item.seq, change.item);
                    }
                }
            }
        }
    }

    fn agy_step(&mut self, row: &[ContentRecord]) {
        let first = &row[0].event;
        let ts = first.timestamp.as_deref().and_then(|t| {
            let (sec, ns) = t.split_once('.')?;
            DateTime::from_timestamp(sec.parse().ok()?, ns.parse().ok()?)
        });
        let step = first.position / 2;
        let base = (step + 1)
            .checked_mul(agy::SLOTS)
            .expect("fixture step index");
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
                    let mut item = TimelineItem {
                        seq: base + slot + i as u64,
                        ts,
                        truncated: false,
                        kind,
                    };
                    parse::cap(&mut item);
                    self.items.insert(item.seq, item);
                }
            }
        }
    }

    pub fn page(&self, direction: TimelineDirection, cursor: Option<u64>, limit: usize) -> Page {
        let mut page = Page::default();
        if direction == TimelineDirection::Tail {
            let mut turns = TurnAccumulator::default();
            for item in self.items.values() {
                turns.push(item, Some("alex"));
            }
            page.turns = turns.finish();
        }
        let mut bytes = 0;
        let fits = |item: &&TimelineItem| {
            bytes += wire_size(item);
            bytes <= FRAME_BUDGET
        };
        let eligible = self.items.values().filter(|item| match direction {
            TimelineDirection::Tail => true,
            TimelineDirection::Before => Some(item.seq) < cursor,
            TimelineDirection::After => Some(item.seq) > cursor,
        });
        page.items = if direction == TimelineDirection::After {
            eligible.take(limit).take_while(fits).cloned().collect()
        } else {
            let mut items: Vec<_> = eligible
                .rev()
                .take(limit)
                .take_while(fits)
                .cloned()
                .collect();
            items.reverse();
            items
        };
        let lo = page.items.first().map(|i| i.seq).or(cursor);
        let hi = page.items.last().map(|i| i.seq).or(cursor);
        page.has_older = self
            .items
            .keys()
            .next()
            .zip(lo)
            .is_some_and(|(a, b)| *a < b);
        page.has_newer = self
            .items
            .keys()
            .next_back()
            .zip(hi)
            .is_some_and(|(a, b)| *a > b);
        page
    }
}

fn directory(r: &ContentRecord) -> Option<String> {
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

fn events(runtime: Runtime, r: &ContentRecord, cwd: Option<&str>) -> Vec<Event> {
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
