//! Session transcripts belong to the person on this machine. Timeline items
//! and titles go only over the local bridge.sock to the person's app. The
//! bridge never sends transcript contents to a Senate server or committee log.
//!
//! Working state is based on observed hooks and liveness. A non-hosted
//! Codex process without a known PID can exit without reporting Stop or
//! SessionEnd. The daemon cannot reliably clear its working state then.

mod acp;
pub(crate) mod agy;
mod codex;
mod content;
#[cfg(feature = "timeline-content")]
pub(crate) use content::AgyReader;
pub(crate) mod observe_tools;
mod parse;
mod titles;

pub(crate) use titles::{SidebarTranscript, TitleCache};

use crate::fsmode::{FileExt, MetadataExt};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::ipc::{
    TimelineDirection, TimelineItem, TimelineKind, TimelineToolDetail, TimelineToolStatus,
};
use crate::session::{Runtime, Session};

// Keep timeline frames at ~1 MiB for responsive streaming even though IPC
// accepts larger single-shot replies (such as docket/inbox snapshots).
const FRAME_BUDGET: usize = (1 << 20) - 8192;
const RETAINED_RECORD_CAPACITY: usize = 1024 * 1024;
const MAX_ITEMS: usize = 300;

pub(crate) fn path(session: &Session) -> Option<PathBuf> {
    if session.runtime == Runtime::Agy {
        return agy::path(session);
    }
    if !matches!(
        session.runtime,
        Runtime::Claude | Runtime::Codex | Runtime::Acp
    ) {
        return None;
    }
    let path = PathBuf::from(session.transcript_path.as_ref()?);
    if !(path.is_absolute() && path.extension().is_some_and(|ext| ext == "jsonl")) {
        return None;
    }
    // `senate acp` writes its own record, at `acp/<native id>.jsonl` in
    // Senate's home: nothing else is read as one.
    if session.runtime == Runtime::Acp {
        let native = session.runtime.native_id(&session.session_id)?;
        let named = path.file_stem().is_some_and(|stem| stem == native)
            && path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|dir| dir == "acp");
        return named.then_some(path);
    }
    Some(path)
}

fn open_file(path: &Path) -> io::Result<File> {
    // An agent supplies this path in its hook. Never wait on a FIFO or read
    // from a device presented as a transcript.
    let file = crate::fsmode::no_follow(OpenOptions::new().read(true)).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a transcript file",
        ));
    }
    Ok(file)
}

mod search;
pub(crate) use search::Index;

#[derive(serde::Serialize, serde::Deserialize)]
struct SearchCheckpoint {
    identity: (u64, u64),
    offset: u64,
    anchor: Vec<u8>,
    reduced: Reducer,
    codex_context: codex::Context,
    /// The joint continuation of a source read through Agentamer. Its
    /// offset and anchor still name the line boundary it reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cursor: Option<agentamer::transcript::BothCursor>,
}

pub(crate) struct Transcript {
    file: BufReader<File>,
    path: PathBuf,
    runtime: Runtime,
    codex_context: codex::Context,
    identity: (u64, u64),
    offset: u64,
    anchor: Vec<u8>,
    record: Vec<u8>,
    reduced: Reducer,
    // A physical line can yield several items. Keep its unconsumed changes
    // when a watch batch hits the wire limit.
    changes: VecDeque<Change>,
    usage: Option<Vec<crate::stats::Usage>>,
    content: Option<Box<content::Jsonl>>,
}

fn identity(meta: &Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

impl Transcript {
    pub(crate) fn open(path: PathBuf, runtime: Runtime) -> io::Result<Self> {
        let file = open_file(&path)?;
        Ok(Self {
            identity: identity(&file.metadata()?),
            file: BufReader::new(file),
            runtime,
            codex_context: codex::Context::default(),
            offset: 0,
            anchor: Vec::new(),
            record: Vec::new(),
            reduced: Reducer::default(),
            changes: VecDeque::new(),
            usage: None,
            content: content::Jsonl::at_path(&path, runtime)?,
            path,
        })
    }

    /// Whether the transcript is read only through Agentamer.
    pub(crate) fn content_driven(&self) -> bool {
        content::reads(self.runtime)
    }

    // Only the person's Timeline, its watch and search scans opt in, through
    // the session's authorized source. Delivery also opens Transcript,
    // including at nonzero handoff offsets. A transcript read only through
    // Agentamer keeps reading the hook's file. Authorization only adds
    // provider summaries, which only the Timeline and Watch ask for.
    #[cfg(feature = "timeline-content")]
    pub(crate) fn enable_content(
        &mut self,
        home: &Path,
        session: &Session,
        summaries: bool,
    ) -> bool {
        if !self.record.is_empty() || self.runtime != session.runtime {
            return false;
        }
        if self.content_driven() {
            if let Some(content) = &mut self.content
                && summaries
                && self.offset == 0
                && content::authorized(home, session, self.identity)
            {
                content.show_summaries();
            }
            return true;
        }
        self.content = content::Jsonl::open(home, session, self.identity, self.offset);
        self.content.is_some()
    }

    /// Collect usage as the transcript is read.
    pub(crate) fn with_usage(&mut self) {
        self.usage = Some(Vec::new());
        if self.content_driven()
            && let Some(content) = &mut self.content
        {
            content.with_usage(None);
        }
    }

    #[cfg(feature = "timeline-content")]
    pub(crate) fn disable_content(&mut self) {
        self.content = None;
    }

    /// Start an append-only watch immediately before a new handoff. Capture
    /// the tail anchor so even a truncate-and-regrow invalidates this watch.
    pub(crate) fn watch_from_end(path: PathBuf, runtime: Runtime) -> io::Result<Self> {
        use std::io::{Seek, SeekFrom};
        let mut transcript = Self::open(path, runtime)?;
        transcript.offset = match &mut transcript.content {
            Some(content) => content.at_end().map_err(io::Error::other)?,
            None => transcript.file.seek(SeekFrom::End(0))?,
        };
        transcript.remember_offset()?;
        Ok(transcript)
    }

    fn resume_search(&mut self, checkpoint: SearchCheckpoint) -> io::Result<bool> {
        if self.identity != checkpoint.identity
            || self.snapshot_len()? < checkpoint.offset
            || checkpoint.anchor.len() as u64 != checkpoint.offset.min(64)
        {
            return Ok(false);
        }
        let mut anchor = [0; 64];
        let bytes = &mut anchor[..checkpoint.anchor.len()];
        self.file
            .get_ref()
            .read_exact_at(bytes, checkpoint.offset - bytes.len() as u64)?;
        if bytes != checkpoint.anchor {
            return Ok(false);
        }
        if self.content_driven() && checkpoint.cursor.is_none() {
            return Ok(false);
        }
        use std::io::{Seek, SeekFrom};
        self.file.seek(SeekFrom::Start(checkpoint.offset))?;
        self.offset = checkpoint.offset;
        if self.content_driven()
            && let Some(content) = &mut self.content
        {
            content.with_usage(checkpoint.cursor);
        }
        self.reduced = checkpoint.reduced;
        self.codex_context = checkpoint.codex_context;
        Ok(true)
    }

    fn search_checkpoint(self) -> io::Result<SearchCheckpoint> {
        // Keep only committed JSONL records. A partial line is re-read once
        // its writer completes it, with no private trailing bytes in the cursor.
        let offset = self.offset - self.record.len() as u64;
        let mut anchor = vec![0; offset.min(64) as usize];
        let start = offset - anchor.len() as u64;
        self.file.get_ref().read_exact_at(&mut anchor, start)?;
        Ok(SearchCheckpoint {
            identity: self.identity,
            offset,
            anchor,
            reduced: self.reduced,
            codex_context: self.codex_context,
            cursor: self
                .content
                .filter(|_| content::reads(self.runtime))
                .and_then(|content| content.usage_cursor()),
        })
    }

    pub(crate) fn snapshot_len(&self) -> io::Result<u64> {
        Ok(self.file.get_ref().metadata()?.len())
    }

    /// An append preserves both inode identity and the bytes immediately
    /// preceding our offset. Checking both catches replacements and a
    /// truncate followed by a write past the old offset between polls.
    pub(crate) fn refreshed_len(&self, path: &Path, runtime: Runtime) -> io::Result<Option<u64>> {
        if path != self.path || runtime != self.runtime {
            return Ok(None);
        }
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.is_file() || self.identity != identity(&meta) || meta.len() < self.offset {
            return Ok(None);
        }
        let mut anchor = [0; 64];
        let bytes = &mut anchor[..self.anchor.len()];
        if !bytes.is_empty() {
            self.file
                .get_ref()
                .read_exact_at(bytes, self.offset - bytes.len() as u64)?;
        }
        Ok((bytes == self.anchor).then_some(meta.len()))
    }

    pub(crate) fn remember_offset(&mut self) -> io::Result<()> {
        let len = self.offset.min(64) as usize;
        self.anchor.resize(len, 0);
        self.file
            .get_ref()
            .read_exact_at(&mut self.anchor, self.offset - len as u64)
    }

    fn read_record(&mut self, until: u64) -> io::Result<bool> {
        while self.offset < until {
            let buffered = self.file.fill_buf()?;
            let remaining = usize::try_from(until - self.offset).unwrap_or(usize::MAX);
            let buffered = &buffered[..buffered.len().min(remaining)];
            if buffered.is_empty() {
                break;
            }
            let newline = buffered.iter().position(|byte| *byte == b'\n');
            let consumed = newline.map_or(buffered.len(), |at| at + 1);
            self.record.extend_from_slice(&buffered[..consumed]);
            self.file.consume(consumed);
            self.offset += consumed as u64;
            if newline.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The next record of a transcript read only through Agentamer.
    fn pull(&mut self, until: u64) -> io::Result<bool> {
        let content = self.content.as_mut().ok_or(io::ErrorKind::NotFound)?;
        let Some((row, boundary)) = content
            .pull(until, &mut self.usage)
            .map_err(io::Error::other)?
        else {
            return Ok(false);
        };
        self.offset = boundary;
        let ts = row[0]
            .event
            .timestamp
            .as_deref()
            .and_then(|t| t.parse().ok());
        for event in content::row_events(self.runtime, &row) {
            // Search counts a reasoning slot as agent activity and never
            // indexes its text. Only the Timeline drops an empty slot.
            if let Some(change) = self.reduced.apply(event, ts)
                && (self.usage.is_some() || !hidden(&change.item))
            {
                self.changes.push_back(change);
            }
        }
        Ok(true)
    }

    fn decode(&mut self, record: &Value) -> Vec<Event> {
        #[cfg(feature = "timeline-content")]
        if let Some(reader) = &mut self.content {
            let position = self.offset - self.record.len() as u64;
            if let Ok(events) = reader.select(position, record, &mut self.codex_context) {
                return events;
            }
            // Do not retry a broken content edge on every subsequent line.
            // The native file, anchor and reducer never stopped advancing.
            self.content = None;
        }
        native_events(self.runtime, record, &mut self.codex_context)
    }

    fn next(&mut self, until: u64) -> io::Result<Option<Change>> {
        loop {
            if let Some(change) = self.changes.pop_front() {
                return Ok(Some(change));
            }
            if self.content_driven() {
                if !self.pull(until)? {
                    return Ok(None);
                }
                continue;
            }
            if !self.read_record(until)? {
                return Ok(None);
            }
            if let Ok(record) = serde_json::from_slice::<Value>(&self.record) {
                let ts = record["timestamp"]
                    .as_str()
                    .and_then(|value| value.parse().ok());
                if let (Some(usage), Some(at)) = (&mut self.usage, ts)
                    && let Some(value) =
                        crate::stats::Usage::jsonl(self.runtime, &record, at, self.offset)
                {
                    usage.push(value);
                }
                for event in self.decode(&record) {
                    if let Some(change) = self.reduced.apply(event, ts) {
                        self.changes.push_back(change);
                    }
                }
            }
            self.record.clear();
            // A large valid result still completes its original call. Once
            // parsed, keep at most a modest buffer for the next record.
            self.record.shrink_to(RETAINED_RECORD_CAPACITY);
        }
    }

    #[cfg(test)]
    pub(crate) fn page(
        &mut self,
        direction: TimelineDirection,
        cursor: Option<u64>,
        limit: usize,
    ) -> io::Result<Page> {
        self.page_for(direction, cursor, limit, None)
    }

    pub(crate) fn page_for(
        &mut self,
        direction: TimelineDirection,
        cursor: Option<u64>,
        limit: usize,
        person: Option<&str>,
    ) -> io::Result<Page> {
        let mut selected: VecDeque<TimelineItem> = VecDeque::new();
        let mut turns = (direction == TimelineDirection::Tail).then(TurnAccumulator::default);
        let end = self.snapshot_len()?;
        let keep_latest = direction != TimelineDirection::After;
        let mut oldest = None;
        let mut newest = None;
        while let Some(Change {
            item, replacement, ..
        }) = self.next(end)?
        {
            let seq = item.seq;
            if replacement {
                if let Ok(index) = selected.binary_search_by_key(&seq, |item| item.seq) {
                    selected[index] = item;
                }
                continue;
            }
            if let Some(acc) = turns.as_mut() {
                acc.push(&item, person);
            }
            oldest.get_or_insert(seq);
            newest = Some(seq);
            let eligible = match direction {
                TimelineDirection::Tail => true,
                TimelineDirection::Before => cursor.is_none_or(|cursor| seq < cursor),
                TimelineDirection::After => cursor.is_none_or(|cursor| seq > cursor),
            };
            if eligible && (selected.len() < limit || keep_latest) {
                if selected.len() == limit {
                    selected.pop_front();
                }
                selected.push_back(item);
            }
        }
        // Preserve contiguity when the socket's frame limit is reached.
        let mut bytes = 0;
        let with_size = |item: &TimelineItem| {
            bytes += wire_size(item);
            bytes <= FRAME_BUDGET
        };
        let items: Vec<_> = if keep_latest {
            let mut items: Vec<_> = selected.into_iter().rev().take_while(with_size).collect();
            items.reverse();
            items
        } else {
            selected.into_iter().take_while(with_size).collect()
        };
        Ok(Page {
            has_older: oldest
                .zip(items.first().map(|item| item.seq).or(cursor))
                .is_some_and(|(oldest, first)| oldest < first),
            has_newer: newest
                .zip(items.last().map(|item| item.seq).or(cursor))
                .is_some_and(|(newest, last)| newest > last),
            items,
            turns: turns.map_or_else(Vec::new, TurnAccumulator::finish),
        })
    }

    pub(crate) fn updates(&mut self, until: u64, after: u64) -> io::Result<Vec<TimelineItem>> {
        let mut batch = BTreeMap::new();
        let mut bytes = 0;
        while let Some(change) = self.next(until)? {
            // A result following the cursor may have arrived between the
            // page and watch requests, including for a much older call.
            if change.item.seq <= after && !(change.replacement && change.position >= after) {
                continue;
            }
            let size = wire_size(&change.item);
            if bytes + size > FRAME_BUDGET || batch.len() >= MAX_ITEMS {
                self.changes.push_front(change);
                break;
            }
            bytes += size;
            batch.insert(change.item.seq, change.item);
        }
        self.remember_offset()?;
        Ok(batch.into_values().collect())
    }
}

fn native_events(runtime: Runtime, record: &Value, codex: &mut codex::Context) -> Vec<Event> {
    match runtime {
        Runtime::Codex => codex::events(record, codex),
        Runtime::Acp => acp::events(record),
        _ => Vec::new(),
    }
}

/// A reasoning slot without a provider summary keeps its ordinal only.
fn hidden(item: &TimelineItem) -> bool {
    matches!(&item.kind, TimelineKind::Reasoning { text } if text.is_empty())
}

fn wire_size(item: &TimelineItem) -> usize {
    serde_json::to_vec(item).map_or(FRAME_BUDGET, |bytes| bytes.len() + 1)
}

#[derive(Default)]
pub(crate) struct Page {
    pub items: Vec<TimelineItem>,
    pub has_older: bool,
    pub has_newer: bool,
    pub turns: Vec<crate::ipc::TimelineTurnSummary>,
}

const MAX_TURN_SUMMARIES: usize = 500;

#[derive(Default)]
pub(crate) struct TurnAccumulator {
    turns: VecDeque<crate::ipc::TimelineTurnSummary>,
}

impl TurnAccumulator {
    pub(crate) fn push(&mut self, item: &TimelineItem, person: Option<&str>) {
        match &item.kind {
            TimelineKind::UserMessage { text } => {
                self.push_turn(item.seq, excerpt(text, 1), item.ts);
            }
            TimelineKind::SenateMessage { from, text, .. }
                if is_person_sender(from.as_deref(), person) =>
            {
                self.push_turn(item.seq, excerpt(text, 1), item.ts);
            }
            TimelineKind::AssistantMessage { text } => {
                if let Some(last) = self.turns.back_mut()
                    && last.reply_preview.is_none()
                {
                    let preview = excerpt(text, 2);
                    if !preview.is_empty() {
                        last.reply_preview = Some(preview);
                    }
                }
            }
            _ => {}
        }
    }

    fn push_turn(&mut self, seq: u64, prompt: String, ts: Option<DateTime<Utc>>) {
        if self.turns.len() == MAX_TURN_SUMMARIES {
            self.turns.pop_front();
        }
        self.turns.push_back(crate::ipc::TimelineTurnSummary {
            seq,
            prompt,
            reply_preview: None,
            ts,
        });
    }

    pub(crate) fn finish(self) -> Vec<crate::ipc::TimelineTurnSummary> {
        self.turns.into_iter().collect()
    }
}

fn is_person_sender(from: Option<&str>, person: Option<&str>) -> bool {
    let Some(from) = from.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if from.contains("(your user)") {
        return true;
    }
    let Some(person) = person.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    fn normalize(raw: &str) -> &str {
        let s = raw.trim().trim_start_matches('[').trim_end_matches(']');
        let s = s.split(" (").next().unwrap_or(s).trim();
        s.strip_prefix("senator::").unwrap_or(s).trim()
    }
    let sender = normalize(from);
    let me = normalize(person);
    !sender.is_empty() && sender.eq_ignore_ascii_case(me)
}

fn excerpt(text: &str, lines: usize) -> String {
    // Bound work on very large messages, keeping the first nonblank lines.
    let mut prefix = text;
    if prefix.len() > 2048 {
        let mut end = 2048;
        while end > 0 && !prefix.is_char_boundary(end) {
            end -= 1;
        }
        prefix = &prefix[..end];
    }
    prefix
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(lines)
        .map(|line| line.chars().take(180).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

struct Change {
    item: TimelineItem,
    replacement: bool,
    // Ordinal of the latest new item as of this change's physical record.
    position: u64,
}

#[derive(PartialEq)]
enum Event {
    Item(TimelineKind),
    Call {
        id: String,
        kind: TimelineKind,
        result: Option<ToolResult>,
    },
    Result {
        id: String,
        result: ToolResult,
    },
}

#[derive(PartialEq)]
struct ToolResult {
    failed: bool,
    output: Option<String>,
    exit_code: Option<i64>,
    /// What the finished call turned out to be, when only its result says
    /// (an ACP edit's diff arrives with its completion).
    detail: Option<TimelineToolDetail>,
}

impl ToolResult {
    fn fold_into(self, item: &mut TimelineItem) {
        if let TimelineKind::ToolCall { status, detail, .. } = &mut item.kind {
            if let Some(finished) = self.detail {
                *detail = finished;
            }
            *status = if self.failed || self.exit_code.is_some_and(|code| code != 0) {
                TimelineToolStatus::Failed
            } else {
                TimelineToolStatus::Completed
            };
            if let TimelineToolDetail::Shell {
                output, exit_code, ..
            } = detail
            {
                *output = self.output;
                *exit_code = self.exit_code;
            }
        }
        parse::cap(item);
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Reducer {
    seq: u64,
    pending: HashMap<String, TimelineItem>,
}

impl Reducer {
    fn apply(&mut self, event: Event, ts: Option<DateTime<Utc>>) -> Option<Change> {
        let mut replacement = false;
        let item = match event {
            Event::Item(kind) => self.new_item(kind, ts),
            Event::Call {
                id,
                kind,
                result: None,
            } => {
                let item = self.new_item(kind, ts);
                self.pending.insert(id, item.clone());
                item
            }
            Event::Call {
                id,
                kind,
                result: Some(result),
            } => {
                let previous = self.pending.remove(&id);
                replacement = previous.is_some();
                let mut item = previous.unwrap_or_else(|| self.new_item(kind, ts));
                result.fold_into(&mut item);
                item
            }
            Event::Result { id, result } => {
                replacement = true;
                let mut item = self.pending.remove(&id)?;
                result.fold_into(&mut item);
                item
            }
        };
        Some(Change {
            item,
            replacement,
            position: self.seq,
        })
    }

    fn new_item(&mut self, kind: TimelineKind, ts: Option<DateTime<Utc>>) -> TimelineItem {
        self.seq += 1;
        let mut item = TimelineItem {
            seq: self.seq,
            ts,
            truncated: false,
            kind,
        };
        parse::cap(&mut item);
        item
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LegacyTranscriptStats {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub token_points: u64,
    pub compaction_notices: u64,
}

/// Run the existing timeline + `stats::Scan` path into an isolated in-memory
/// SQLite database for shadow differential comparison without touching live
/// persistence.
#[cfg(test)]
pub(crate) fn legacy_stats_and_notices(
    runtime: Runtime,
    path: &Path,
) -> anyhow::Result<LegacyTranscriptStats> {
    let conn = rusqlite::Connection::open_in_memory()?;
    conn.execute_batch(crate::stats::SCHEMA)?;
    let session_id = "shadow-compare";
    let mut scan = crate::stats::Scan::default();
    let mut compaction_notices = 0u64;

    if runtime == Runtime::Agy {
        let mut watch = agy::Watch::open(path.to_path_buf(), 0)
            .map_err(|e| anyhow::anyhow!("{}", e.message()))?;
        loop {
            let (items, more) = watch
                .index_batch(path)
                .map_err(|e| anyhow::anyhow!("{}", e.message()))?;
            for item in items {
                if matches!(
                    &item.kind,
                    TimelineKind::Notice { text, .. }
                        if matches!(text.as_str(), "Context compacted" | "Conversation compacted")
                ) {
                    compaction_notices += 1;
                }
                scan.timeline(&conn, session_id, &item)?;
            }
            if !more {
                break;
            }
        }
        let usages = agy::stats_usage(path, &mut scan.generation_high)
            .map_err(|e| anyhow::anyhow!("{}", e.message()))?;
        for usage in usages {
            scan.usage(&conn, session_id, usage)?;
        }
    } else {
        let mut transcript = Transcript::open(path.to_path_buf(), runtime)?;
        transcript.with_usage();
        let end = transcript.snapshot_len()?;
        while let Some(change) = transcript.next(end)? {
            if !change.replacement
                && matches!(
                    &change.item.kind,
                    TimelineKind::Notice { text, .. }
                        if matches!(text.as_str(), "Context compacted" | "Conversation compacted")
                )
            {
                compaction_notices += 1;
            }
            scan.timeline(&conn, session_id, &change.item)?;
        }
        if let Some(usages) = transcript.usage.as_mut() {
            for usage in usages.drain(..) {
                scan.usage(&conn, session_id, usage)?;
            }
        }
    }

    let (input_tokens, output_tokens, token_points): (i64, i64, i64) = conn.query_row(
        "SELECT coalesce(sum(input), 0), coalesce(sum(output), 0), count(*)
         FROM stat_points WHERE session = ?1 AND kind = 'tokens'",
        [session_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;

    Ok(LegacyTranscriptStats {
        input_tokens: u64::try_from(input_tokens).unwrap_or(0),
        output_tokens: u64::try_from(output_tokens).unwrap_or(0),
        token_points: u64::try_from(token_points).unwrap_or(0),
        compaction_notices,
    })
}

#[cfg(test)]
mod comparison;
#[cfg(test)]
mod tests;
