//! Bounded, replayable session context observation and incremental folding.
//!
//! Wraps [`agentamer::transcript::ContextSnapshot`] while keeping semantic
//! compactions (`Full`), native checkpoints (`Checkpoint`), and
//! micro-compactions (`Micro`) strictly separated, capturing bounded boundary
//! records, categorizing tool invocations from tool-name metadata alone,
//! optionally tracking keyed HMAC-SHA256 repeated-result and repeated-read
//! counts without storing raw digests on public surfaces, and supporting
//! configurable pre/post-boundary request-window comparisons.

use std::collections::VecDeque;

use agentamer::transcript::{
    CompactionKind, ContextSnapshot, Cursor, Event, Kind, Limits, Runtime as TranscriptRuntime,
    Status, TokenUsage, Transcript,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::source::AuthorizedTranscriptSource;
use crate::session::Runtime;

/// Reader schema version stored alongside persisted cursors and aggregates.
/// Bumping this version triggers an atomic rescan on next observation.
pub const READER_STATE_VERSION: u32 = 1;

/// Default request-window sizes used for `--history` comparisons when the
/// caller specifies no explicit `--window`.
pub const DEFAULT_COMPARISON_WINDOWS: [u64; 3] = [10, 20, 40];

/// Maximum request-window size retained in the per-session ring buffer.
pub const MAX_COMPARISON_WINDOW: u64 = 128;

const MAX_BOUNDARIES: usize = 128;
const MAX_WINDOW_RING: usize = 128;
const MAX_BOUNDARY_WINDOW: usize = 64;
const MAX_PENDING_CALLS: usize = 128;
const MAX_FINGERPRINT_RING: usize = 256;

/// Token usage fields with unknown components preserved as `None` (never
/// fabricated as `0`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsageView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncached_input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_output: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_output: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
}

impl TokenUsageView {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn from_agentamer(u: TokenUsage) -> Self {
        Self {
            input: u.input,
            uncached_input: u.uncached,
            cached_input: u.cached,
            cache_creation_input: u.creation,
            output: u.output,
            reasoning_output: u.reasoning,
            visible_output: u.visible,
            total: u.total,
        }
    }

    fn merge_update(&mut self, next: TokenUsage, runtime: TranscriptRuntime) -> bool {
        let mut changed = false;
        for (slot, val) in [
            (&mut self.input, next.input),
            (&mut self.uncached_input, next.uncached),
            (&mut self.cached_input, next.cached),
            (&mut self.cache_creation_input, next.creation),
            (&mut self.output, next.output),
            (&mut self.reasoning_output, next.reasoning),
            (&mut self.visible_output, next.visible),
            (&mut self.total, next.total),
        ] {
            if let Some(v) = val
                && *slot != Some(v)
            {
                *slot = Some(v);
                changed = true;
            }
        }
        if runtime == TranscriptRuntime::Claude
            && let (Some(raw), Some(create), Some(read)) = (
                self.uncached_input,
                self.cache_creation_input,
                self.cached_input,
            )
        {
            let recomputed = raw.checked_add(create).and_then(|n| n.checked_add(read));
            if self.input != recomputed {
                self.input = recomputed;
                changed = true;
            }
        }
        changed
    }
}

/// Source of a current context-window occupancy measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OccupancySource {
    /// Authoritative live ACP `usage_update` (`used / size`).
    AcpLive,
    /// Latest cache-inclusive request input in the current segment compared
    /// against the runtime-reported model context window.
    LastRequestInput,
}

/// Current context-window capacity and occupancy, strictly separated from
/// cumulative request token totals.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextWindowView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occupancy_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occupancy_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<OccupancySource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub window_changes: u64,
}

/// Observed request and token consumption aggregates. Presented explicitly as
/// observed transcript activity, never as authoritative provider billing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RequestActivityView {
    pub observed_requests: u64,
    #[serde(default)]
    pub incomplete_requests: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_request: Option<TokenUsageView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "TokenUsageView::is_empty")]
    pub recorded_cumulative: TokenUsageView,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_cumulative: Option<TokenUsageView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ratio: Option<f64>,
    #[serde(default)]
    pub counter_resets: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub overflow: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub model_changes: u64,
}

/// Evidence category of a native context compression or checkpoint boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionBoundaryKind {
    /// Semantic compaction boundary (`Codex` compacted / `Claude` compact_boundary).
    Full,
    /// Native checkpoint (`agy` completed step 23); never conflated with `Full`.
    Checkpoint,
    /// Micro-compaction boundary (`Claude` microcompact_boundary).
    Micro,
    /// Unclassified compaction record.
    Unknown,
}

impl CompactionBoundaryKind {
    pub fn from_agentamer(kind: CompactionKind) -> Self {
        match kind {
            CompactionKind::Full => Self::Full,
            CompactionKind::Checkpoint => Self::Checkpoint,
            CompactionKind::Micro => Self::Micro,
            _ => Self::Unknown,
        }
    }
}

/// Which native decoder produced a compaction boundary observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundaryObservationSource {
    CodexTranscript,
    ClaudeTranscript,
    AgyDatabase,
}

impl BoundaryObservationSource {
    pub fn from_runtime(runtime: Runtime) -> Self {
        match runtime {
            Runtime::Codex => Self::CodexTranscript,
            Runtime::Claude => Self::ClaudeTranscript,
            Runtime::Agy | Runtime::Acp => Self::AgyDatabase,
        }
    }
}

/// Metadata-only record of an observed compaction or checkpoint boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionBoundaryRecord {
    pub ordinal: u64,
    pub kind: CompactionBoundaryKind,
    pub position: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    pub source: BoundaryObservationSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_window_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_peak_input_tokens: Option<u64>,
    pub requests_before: u64,
    pub tool_calls_before: u64,
    pub tool_output_bytes_before: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub order_uncertain: bool,
}

/// Compaction and checkpoint counts and post-boundary activity counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionSummaryView {
    pub semantic_compactions: u64,
    pub checkpoints: u64,
    pub micro_compactions: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unknown_boundaries: u64,
    pub requests_since_last_boundary: u64,
    pub tool_calls_since_last_boundary: u64,
    pub tool_output_bytes_since_last_boundary: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_boundary: Option<CompactionBoundaryRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boundaries: Vec<CompactionBoundaryRecord>,
}

/// Coarse tool category derived strictly from tool-name metadata (never from
/// command arguments or file paths).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCategory {
    ReadOrSearch,
    EditOrWrite,
    ShellOrExec,
    Mcp,
    Other,
}

impl ToolCategory {
    pub fn classify(tool_name: Option<&str>) -> Self {
        let Some(raw) = tool_name else {
            return Self::Other;
        };
        if raw.starts_with("mcp__")
            || matches!(raw, "call_mcp_tool" | "list_resources" | "read_resource")
        {
            return Self::Mcp;
        }
        let lower = raw.to_ascii_lowercase();
        match lower.as_str() {
            "read" | "read_file" | "view_file" | "view_file_outline" | "view_code_item" | "cat"
            | "grep" | "grep_search" | "rg" | "glob" | "find" | "find_by_name" | "list_dir"
            | "ls" | "search" | "web_search" | "search_web" | "webfetch" | "web_fetch"
            | "read_url_content" => Self::ReadOrSearch,
            "edit"
            | "edit_file"
            | "multi_edit"
            | "multiedit"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "write"
            | "write_file"
            | "write_to_file"
            | "apply_patch"
            | "notebookedit"
            | "notebook_edit"
            | "create_file" => Self::EditOrWrite,
            "bash" | "sh" | "shell" | "local_shell" | "exec_command" | "run_command"
            | "write_stdin" | "send_command_input" | "command_status" => Self::ShellOrExec,
            _ => Self::Other,
        }
    }
}

/// Tool call counts broken down by [`ToolCategory`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCategoryCounts {
    pub read_or_search: u64,
    pub edit_or_write: u64,
    pub shell_or_exec: u64,
    pub mcp: u64,
    pub other: u64,
}

impl ToolCategoryCounts {
    fn record(&mut self, category: ToolCategory) {
        match category {
            ToolCategory::ReadOrSearch => self.read_or_search += 1,
            ToolCategory::EditOrWrite => self.edit_or_write += 1,
            ToolCategory::ShellOrExec => self.shell_or_exec += 1,
            ToolCategory::Mcp => self.mcp += 1,
            ToolCategory::Other => self.other += 1,
        }
    }
}

/// Tool invocation, volume, failure, and optional privacy-preserving
/// repeated-result statistics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolActivityView {
    pub tool_calls: u64,
    pub tool_results: u64,
    pub failed_results: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub interrupted_results: u64,
    pub argument_bytes: u64,
    pub result_bytes: u64,
    pub categories: ToolCategoryCounts,
    pub fingerprints_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeated_result_calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeated_result_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeated_read_calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeated_read_equal_results: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeated_read_changed_results: Option<u64>,
}

/// Per-request metadata summary stored in a bounded ring to support
/// caller-configured window comparisons (`10`, `20`, `40`, etc.) without
/// protocol-hardcoded aggregates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestWindowEntry {
    pub request_ordinal: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub segment: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    #[serde(default, skip_serializing_if = "TokenUsageView::is_empty")]
    pub usage: TokenUsageView,
    pub tool_calls: u64,
    pub read_calls: u64,
    pub tool_result_bytes: u64,
    pub repeated_result_calls: u64,
    pub repeated_read_calls: u64,
}

/// Aggregated statistics across a slice of up to `window_requests` requests.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowStatsView {
    pub window_requests: u64,
    pub observed_requests: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    pub tool_calls: u64,
    pub read_calls: u64,
    pub tool_result_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeated_result_calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeated_read_calls: Option<u64>,
}

/// Comparison of up to `window_requests` immediately before vs immediately
/// after the latest observed compaction or checkpoint boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundaryWindowComparison {
    pub boundary_ordinal: u64,
    pub boundary_kind: CompactionBoundaryKind,
    pub window_requests: u64,
    pub before: WindowStatsView,
    pub after: WindowStatsView,
}

/// Overall completeness of an observation report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageState {
    Complete,
    Partial,
    #[default]
    Unavailable,
    Disabled,
}

/// Explicit reason why context observation is unavailable or degraded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextUnavailableReason {
    Disabled,
    NoTranscriptSource,
    NativeAcpOnly,
    MissingIdentity,
    SourceUnavailable,
    UnsupportedSchema,
    SessionMismatch,
    Busy,
}

/// Freshness, discontinuity, and diagnostic metadata for a context report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationQualityView {
    pub coverage: CoverageState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<ContextUnavailableReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_observed_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_discontinuity_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub discontinuities: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending_tail: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more_pending: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub order_uncertain: bool,
    #[serde(default)]
    pub diagnostics_count: u64,
    #[serde(default)]
    pub sidechain_excluded: u64,
    #[serde(default)]
    pub missing_volume_events: u64,
    #[serde(default)]
    pub acp_live_present: bool,
    #[serde(default)]
    pub native_transcript_present: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PendingSegmentTools {
    tool_calls: u64,
    read_calls: u64,
    tool_result_bytes: u64,
    repeated_result_calls: u64,
    repeated_read_calls: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PendingCallRecord {
    call_id: String,
    tool_name: Option<String>,
    category: ToolCategory,
    arg_fingerprint: Option<[u8; 32]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReadFingerprintPair {
    tool_name: String,
    arg_fingerprint: [u8; 32],
    last_result_fingerprint: [u8; 32],
    segment: u64,
}

/// Internal durable state committed atomically alongside its [`Cursor`].
/// Never sent directly over IPC: only derived metadata views leave the store.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextObservationState {
    pub snapshot: ContextSnapshot,
    pub runtime: Runtime,
    pub fingerprints_enabled: bool,
    pub semantic_compactions: u64,
    pub checkpoints: u64,
    pub micro_compactions: u64,
    pub unknown_boundaries: u64,
    pub total_boundaries_observed: u64,
    pub current_segment: u64,
    pub has_boundary_since_last_request: bool,
    pub requests_since_last_boundary: u64,
    pub tool_calls_since_last_boundary: u64,
    pub tool_output_bytes_since_last_boundary: u64,
    pub interrupted_results: u64,
    pub categories: ToolCategoryCounts,
    pub boundaries: VecDeque<CompactionBoundaryRecord>,
    pub window_ring: VecDeque<RequestWindowEntry>,
    pub pre_boundary_window: VecDeque<RequestWindowEntry>,
    pub post_boundary_window: VecDeque<RequestWindowEntry>,
    pending_segment_tools: PendingSegmentTools,
    pending_calls: VecDeque<PendingCallRecord>,
    recent_result_fingerprints: VecDeque<[u8; 32]>,
    recent_read_pairs: VecDeque<ReadFingerprintPair>,
    pub repeated_result_calls: u64,
    pub repeated_result_bytes: u64,
    pub repeated_read_calls: u64,
    pub repeated_read_equal_results: u64,
    pub repeated_read_changed_results: u64,
    pub more_pending: bool,
    pub last_observed_at: Option<DateTime<Utc>>,
}

impl ContextObservationState {
    pub fn new(runtime: Runtime, fingerprints_enabled: bool) -> Self {
        Self {
            runtime,
            fingerprints_enabled,
            ..Self::default()
        }
    }

    /// Fold one event emitted by [`Transcript::poll`] in native order.
    pub fn observe_event(&mut self, event: &Event) {
        if event.sidechain {
            self.snapshot.observe(event);
            return;
        }

        if let Kind::Compaction(raw_kind) = event.kind {
            let seg_requests = self.requests_since_last_boundary;
            let seg_tools = self.tool_calls_since_last_boundary;
            let seg_tool_bytes = self.tool_output_bytes_since_last_boundary;
            let ending_segment = self.current_segment;

            self.pre_boundary_window = self
                .window_ring
                .iter()
                .filter(|entry| entry.segment == ending_segment)
                .rev()
                .take(MAX_BOUNDARY_WINDOW)
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            self.post_boundary_window.clear();

            self.snapshot.observe(event);

            let kind = CompactionBoundaryKind::from_agentamer(raw_kind);
            match kind {
                CompactionBoundaryKind::Full => self.semantic_compactions += 1,
                CompactionBoundaryKind::Checkpoint => self.checkpoints += 1,
                CompactionBoundaryKind::Micro => self.micro_compactions += 1,
                CompactionBoundaryKind::Unknown => self.unknown_boundaries += 1,
            }
            self.total_boundaries_observed += 1;

            let (before_input_tokens, previous_peak_input_tokens) = self
                .snapshot
                .last_compaction
                .as_ref()
                .map(|b| (b.before, b.previous_peak))
                .unwrap_or((None, None));

            let record = CompactionBoundaryRecord {
                ordinal: self.total_boundaries_observed,
                kind,
                position: event.position,
                timestamp: event.timestamp.clone(),
                native_session_id: event
                    .session_id
                    .clone()
                    .or_else(|| self.snapshot.session_id.clone()),
                source: BoundaryObservationSource::from_runtime(self.runtime),
                window_id: event.window_id.clone(),
                previous_window_id: event.previous_window_id.clone(),
                before_input_tokens,
                after_input_tokens: None,
                previous_peak_input_tokens,
                requests_before: seg_requests,
                tool_calls_before: seg_tools,
                tool_output_bytes_before: seg_tool_bytes,
                order_uncertain: self.snapshot.order_uncertain,
            };
            if self.boundaries.len() >= MAX_BOUNDARIES {
                self.boundaries.pop_front();
            }
            self.boundaries.push_back(record);

            self.current_segment += 1;
            self.has_boundary_since_last_request = true;
            self.requests_since_last_boundary = 0;
            self.tool_calls_since_last_boundary = 0;
            self.tool_output_bytes_since_last_boundary = 0;
            self.pending_segment_tools = PendingSegmentTools::default();
            return;
        }

        let requests_before = self.snapshot.requests;
        self.snapshot.observe(event);
        let requests_after = self.snapshot.requests;

        if self.snapshot.order_uncertain
            && let Some(last) = self.boundaries.back_mut()
        {
            last.order_uncertain = true;
            last.before_input_tokens = None;
            last.after_input_tokens = None;
            last.previous_peak_input_tokens = None;
        }

        match event.kind {
            Kind::Usage => {
                let Some(raw_usage) = event.usage else {
                    return;
                };
                if requests_after > requests_before {
                    self.has_boundary_since_last_request = false;
                    self.requests_since_last_boundary += 1;
                    if self.requests_since_last_boundary == 1
                        && !self.snapshot.order_uncertain
                        && let Some(last_boundary) = self.boundaries.back_mut()
                    {
                        last_boundary.after_input_tokens =
                            self.snapshot.last_compaction.as_ref().and_then(|b| b.after);
                    }
                    let pending = std::mem::take(&mut self.pending_segment_tools);
                    let entry = RequestWindowEntry {
                        request_ordinal: requests_after,
                        request_id: event.request_id.clone(),
                        segment: self.current_segment,
                        timestamp: event.timestamp.clone(),
                        usage: TokenUsageView::from_agentamer(raw_usage),
                        tool_calls: pending.tool_calls,
                        read_calls: pending.read_calls,
                        tool_result_bytes: pending.tool_result_bytes,
                        repeated_result_calls: pending.repeated_result_calls,
                        repeated_read_calls: pending.repeated_read_calls,
                    };
                    if self.window_ring.len() >= MAX_WINDOW_RING {
                        self.window_ring.pop_front();
                    }
                    self.window_ring.push_back(entry.clone());
                    if self.total_boundaries_observed > 0
                        && self.post_boundary_window.len() < MAX_BOUNDARY_WINDOW
                    {
                        self.post_boundary_window.push_back(entry);
                    }
                } else if let Some(req_id) = event.request_id.as_deref() {
                    for ring in [&mut self.window_ring, &mut self.post_boundary_window] {
                        if let Some(existing) = ring
                            .iter_mut()
                            .rev()
                            .find(|e| e.request_id.as_deref() == Some(req_id))
                        {
                            existing.usage.merge_update(raw_usage, event.runtime);
                        }
                    }
                    if !self.snapshot.order_uncertain
                        && let Some(last_boundary) = self.boundaries.back_mut()
                        && let Some(after) =
                            self.snapshot.last_compaction.as_ref().and_then(|b| b.after)
                    {
                        last_boundary.after_input_tokens = Some(after);
                    }
                }
            }
            Kind::ToolCall => {
                self.tool_calls_since_last_boundary += 1;
                let category = ToolCategory::classify(event.tool_name.as_deref());
                self.categories.record(category);
                let is_read = u64::from(category == ToolCategory::ReadOrSearch);
                self.attribute_to_current_segment_request(|entry| {
                    *entry.tool_calls += 1;
                    *entry.read_calls += is_read;
                });
                if let Some(call_id) = event.call_id.as_ref() {
                    if self.pending_calls.len() >= MAX_PENDING_CALLS {
                        self.pending_calls.pop_front();
                    }
                    self.pending_calls.push_back(PendingCallRecord {
                        call_id: call_id.clone(),
                        tool_name: event.tool_name.clone(),
                        category,
                        arg_fingerprint: if self.fingerprints_enabled {
                            event.fingerprint
                        } else {
                            None
                        },
                    });
                }
            }
            Kind::ToolResult => {
                let bytes = event.bytes.unwrap_or(0);
                self.tool_output_bytes_since_last_boundary = self
                    .tool_output_bytes_since_last_boundary
                    .saturating_add(bytes);
                if event.status == Some(Status::Interrupted) {
                    self.interrupted_results += 1;
                }

                let paired = event.call_id.as_deref().and_then(|cid| {
                    let pos = self
                        .pending_calls
                        .iter()
                        .rposition(|p| p.call_id.as_str() == cid)?;
                    self.pending_calls.remove(pos)
                });

                let mut repeated_result_hit = 0u64;
                let mut repeated_read_hit = 0u64;

                if self.fingerprints_enabled
                    && event.status == Some(Status::Success)
                    && let Some(res_fp) = event.fingerprint
                {
                    if self.recent_result_fingerprints.contains(&res_fp) {
                        self.repeated_result_calls += 1;
                        self.repeated_result_bytes =
                            self.repeated_result_bytes.saturating_add(bytes);
                        repeated_result_hit = 1;
                    } else {
                        if self.recent_result_fingerprints.len() >= MAX_FINGERPRINT_RING {
                            self.recent_result_fingerprints.pop_front();
                        }
                        self.recent_result_fingerprints.push_back(res_fp);
                    }

                    if let Some(call) = paired
                        && call.category == ToolCategory::ReadOrSearch
                        && let (Some(tool_name), Some(arg_fp)) = (
                            call.tool_name.or_else(|| event.tool_name.clone()),
                            call.arg_fingerprint,
                        )
                    {
                        if let Some(prev_idx) = self
                            .recent_read_pairs
                            .iter()
                            .rposition(|p| p.tool_name == tool_name && p.arg_fingerprint == arg_fp)
                        {
                            self.repeated_read_calls += 1;
                            repeated_read_hit = 1;
                            if self.recent_read_pairs[prev_idx].last_result_fingerprint == res_fp {
                                self.repeated_read_equal_results += 1;
                            } else {
                                self.repeated_read_changed_results += 1;
                            }
                            self.recent_read_pairs[prev_idx].last_result_fingerprint = res_fp;
                            self.recent_read_pairs[prev_idx].segment = self.current_segment;
                        } else {
                            if self.recent_read_pairs.len() >= MAX_FINGERPRINT_RING {
                                self.recent_read_pairs.pop_front();
                            }
                            self.recent_read_pairs.push_back(ReadFingerprintPair {
                                tool_name,
                                arg_fingerprint: arg_fp,
                                last_result_fingerprint: res_fp,
                                segment: self.current_segment,
                            });
                        }
                    }
                }

                self.attribute_to_current_segment_request(|entry| {
                    *entry.tool_result_bytes = entry.tool_result_bytes.saturating_add(bytes);
                    *entry.repeated_result_calls += repeated_result_hit;
                    *entry.repeated_read_calls += repeated_read_hit;
                });
            }
            _ => {}
        }
    }

    fn attribute_to_current_segment_request(
        &mut self,
        mut apply: impl FnMut(&mut PendingViewMut<'_>),
    ) {
        let current_segment = self.current_segment;
        if let Some(last) = self
            .window_ring
            .back_mut()
            .filter(|e| e.segment == current_segment)
        {
            let ordinal = last.request_ordinal;
            let mut view = PendingViewMut {
                tool_calls: &mut last.tool_calls,
                read_calls: &mut last.read_calls,
                tool_result_bytes: &mut last.tool_result_bytes,
                repeated_result_calls: &mut last.repeated_result_calls,
                repeated_read_calls: &mut last.repeated_read_calls,
            };
            apply(&mut view);
            if let Some(post) = self
                .post_boundary_window
                .iter_mut()
                .rev()
                .find(|e| e.request_ordinal == ordinal)
            {
                post.tool_calls = last.tool_calls;
                post.read_calls = last.read_calls;
                post.tool_result_bytes = last.tool_result_bytes;
                post.repeated_result_calls = last.repeated_result_calls;
                post.repeated_read_calls = last.repeated_read_calls;
            }
        } else {
            let p = &mut self.pending_segment_tools;
            let mut view = PendingViewMut {
                tool_calls: &mut p.tool_calls,
                read_calls: &mut p.read_calls,
                tool_result_bytes: &mut p.tool_result_bytes,
                repeated_result_calls: &mut p.repeated_result_calls,
                repeated_read_calls: &mut p.repeated_read_calls,
            };
            apply(&mut view);
        }
    }

    /// Compute recent trailing request-window summaries for each requested size.
    pub fn recent_windows(&self, windows: &[u64]) -> Vec<WindowStatsView> {
        windows
            .iter()
            .copied()
            .map(|w| {
                let take_n =
                    usize::try_from(w.min(MAX_COMPARISON_WINDOW)).unwrap_or(MAX_WINDOW_RING);
                let slice: Vec<&RequestWindowEntry> =
                    self.window_ring.iter().rev().take(take_n).collect();
                summarize_window(w, slice.into_iter().rev(), self.fingerprints_enabled)
            })
            .collect()
    }

    /// Compute pre- vs post-boundary request-window comparisons for the latest
    /// observed compaction or checkpoint boundary, if one exists.
    pub fn latest_boundary_comparisons(&self, windows: &[u64]) -> Vec<BoundaryWindowComparison> {
        let Some(boundary) = self.boundaries.back() else {
            return Vec::new();
        };
        windows
            .iter()
            .copied()
            .map(|w| {
                let take_n = usize::try_from(w.min(MAX_BOUNDARY_WINDOW as u64))
                    .unwrap_or(MAX_BOUNDARY_WINDOW);
                let before_slice: Vec<&RequestWindowEntry> =
                    self.pre_boundary_window.iter().rev().take(take_n).collect();
                let before =
                    summarize_window(w, before_slice.into_iter().rev(), self.fingerprints_enabled);
                let after = summarize_window(
                    w,
                    self.post_boundary_window.iter().take(take_n),
                    self.fingerprints_enabled,
                );
                BoundaryWindowComparison {
                    boundary_ordinal: boundary.ordinal,
                    boundary_kind: boundary.kind,
                    window_requests: w,
                    before,
                    after,
                }
            })
            .collect()
    }

    pub(super) fn to_stored_parts(&self) -> StoredStateParts {
        StoredStateParts {
            snapshot: StoredSnapshotBlob {
                snapshot: self.snapshot.clone(),
                runtime: self.runtime,
                semantic_compactions: self.semantic_compactions,
                checkpoints: self.checkpoints,
                micro_compactions: self.micro_compactions,
                unknown_boundaries: self.unknown_boundaries,
                total_boundaries_observed: self.total_boundaries_observed,
                current_segment: self.current_segment,
                has_boundary_since_last_request: self.has_boundary_since_last_request,
                requests_since_last_boundary: self.requests_since_last_boundary,
                tool_calls_since_last_boundary: self.tool_calls_since_last_boundary,
                tool_output_bytes_since_last_boundary: self.tool_output_bytes_since_last_boundary,
            },
            boundaries: self.boundaries.clone(),
            window_ring: StoredWindowRingBlob {
                window_ring: self.window_ring.clone(),
                pre_boundary_window: self.pre_boundary_window.clone(),
                post_boundary_window: self.post_boundary_window.clone(),
            },
            tool_summary: StoredToolSummaryBlob {
                categories: self.categories,
                interrupted_results: self.interrupted_results,
                fingerprints_enabled: self.fingerprints_enabled,
                repeated_result_calls: self.repeated_result_calls,
                repeated_result_bytes: self.repeated_result_bytes,
                repeated_read_calls: self.repeated_read_calls,
                repeated_read_equal_results: self.repeated_read_equal_results,
                repeated_read_changed_results: self.repeated_read_changed_results,
                pending_segment_tools: self.pending_segment_tools,
                pending_calls: self.pending_calls.clone(),
                recent_result_fingerprints: self.recent_result_fingerprints.clone(),
                recent_read_pairs: self.recent_read_pairs.clone(),
            },
            diagnostics: StoredDiagnosticsBlob {
                more_pending: self.more_pending,
                pending_tail: self.snapshot.pending,
                order_uncertain: self.snapshot.order_uncertain,
                diagnostics_count: self.snapshot.diagnostics,
                sidechain_excluded: self.snapshot.excluded,
                missing_volume_events: self.snapshot.volume.missing,
                last_observed_at: self.last_observed_at,
            },
        }
    }

    pub(super) fn from_stored_parts(parts: StoredStateParts) -> Self {
        Self {
            snapshot: parts.snapshot.snapshot,
            runtime: parts.snapshot.runtime,
            fingerprints_enabled: parts.tool_summary.fingerprints_enabled,
            semantic_compactions: parts.snapshot.semantic_compactions,
            checkpoints: parts.snapshot.checkpoints,
            micro_compactions: parts.snapshot.micro_compactions,
            unknown_boundaries: parts.snapshot.unknown_boundaries,
            total_boundaries_observed: parts.snapshot.total_boundaries_observed,
            current_segment: parts.snapshot.current_segment,
            has_boundary_since_last_request: parts.snapshot.has_boundary_since_last_request,
            requests_since_last_boundary: parts.snapshot.requests_since_last_boundary,
            tool_calls_since_last_boundary: parts.snapshot.tool_calls_since_last_boundary,
            tool_output_bytes_since_last_boundary: parts
                .snapshot
                .tool_output_bytes_since_last_boundary,
            interrupted_results: parts.tool_summary.interrupted_results,
            categories: parts.tool_summary.categories,
            boundaries: parts.boundaries,
            window_ring: parts.window_ring.window_ring,
            pre_boundary_window: parts.window_ring.pre_boundary_window,
            post_boundary_window: parts.window_ring.post_boundary_window,
            pending_segment_tools: parts.tool_summary.pending_segment_tools,
            pending_calls: parts.tool_summary.pending_calls,
            recent_result_fingerprints: parts.tool_summary.recent_result_fingerprints,
            recent_read_pairs: parts.tool_summary.recent_read_pairs,
            repeated_result_calls: parts.tool_summary.repeated_result_calls,
            repeated_result_bytes: parts.tool_summary.repeated_result_bytes,
            repeated_read_calls: parts.tool_summary.repeated_read_calls,
            repeated_read_equal_results: parts.tool_summary.repeated_read_equal_results,
            repeated_read_changed_results: parts.tool_summary.repeated_read_changed_results,
            more_pending: parts.diagnostics.more_pending,
            last_observed_at: parts.diagnostics.last_observed_at,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct StoredSnapshotBlob {
    snapshot: ContextSnapshot,
    runtime: Runtime,
    semantic_compactions: u64,
    checkpoints: u64,
    micro_compactions: u64,
    unknown_boundaries: u64,
    total_boundaries_observed: u64,
    current_segment: u64,
    has_boundary_since_last_request: bool,
    requests_since_last_boundary: u64,
    tool_calls_since_last_boundary: u64,
    tool_output_bytes_since_last_boundary: u64,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct StoredWindowRingBlob {
    window_ring: VecDeque<RequestWindowEntry>,
    pre_boundary_window: VecDeque<RequestWindowEntry>,
    post_boundary_window: VecDeque<RequestWindowEntry>,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct StoredToolSummaryBlob {
    categories: ToolCategoryCounts,
    interrupted_results: u64,
    fingerprints_enabled: bool,
    repeated_result_calls: u64,
    repeated_result_bytes: u64,
    repeated_read_calls: u64,
    repeated_read_equal_results: u64,
    repeated_read_changed_results: u64,
    pending_segment_tools: PendingSegmentTools,
    pending_calls: VecDeque<PendingCallRecord>,
    recent_result_fingerprints: VecDeque<[u8; 32]>,
    recent_read_pairs: VecDeque<ReadFingerprintPair>,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct StoredDiagnosticsBlob {
    more_pending: bool,
    pending_tail: bool,
    order_uncertain: bool,
    diagnostics_count: u64,
    sidechain_excluded: u64,
    missing_volume_events: u64,
    last_observed_at: Option<DateTime<Utc>>,
}

pub(super) struct StoredStateParts {
    pub snapshot: StoredSnapshotBlob,
    pub boundaries: VecDeque<CompactionBoundaryRecord>,
    pub window_ring: StoredWindowRingBlob,
    pub tool_summary: StoredToolSummaryBlob,
    pub diagnostics: StoredDiagnosticsBlob,
}

struct PendingViewMut<'a> {
    tool_calls: &'a mut u64,
    read_calls: &'a mut u64,
    tool_result_bytes: &'a mut u64,
    repeated_result_calls: &'a mut u64,
    repeated_read_calls: &'a mut u64,
}

fn summarize_window<'a>(
    window_requests: u64,
    entries: impl Iterator<Item = &'a RequestWindowEntry>,
    fingerprints_enabled: bool,
) -> WindowStatsView {
    let mut observed_requests = 0u64;
    let mut input_sum: Option<u64> = None;
    let mut cached_sum: Option<u64> = None;
    let mut output_sum: Option<u64> = None;
    let mut tool_calls = 0u64;
    let mut read_calls = 0u64;
    let mut tool_result_bytes = 0u64;
    let mut repeated_result_calls = 0u64;
    let mut repeated_read_calls = 0u64;

    for entry in entries {
        observed_requests += 1;
        if let Some(inp) = entry.usage.input {
            input_sum = Some(input_sum.unwrap_or(0).saturating_add(inp));
        }
        if let Some(cached) = entry.usage.cached_input {
            cached_sum = Some(cached_sum.unwrap_or(0).saturating_add(cached));
        }
        if let Some(out) = entry.usage.output {
            output_sum = Some(output_sum.unwrap_or(0).saturating_add(out));
        }
        tool_calls = tool_calls.saturating_add(entry.tool_calls);
        read_calls = read_calls.saturating_add(entry.read_calls);
        tool_result_bytes = tool_result_bytes.saturating_add(entry.tool_result_bytes);
        repeated_result_calls = repeated_result_calls.saturating_add(entry.repeated_result_calls);
        repeated_read_calls = repeated_read_calls.saturating_add(entry.repeated_read_calls);
    }

    WindowStatsView {
        window_requests,
        observed_requests,
        input_tokens: input_sum,
        cached_input_tokens: cached_sum,
        output_tokens: output_sum,
        tool_calls,
        read_calls,
        tool_result_bytes,
        repeated_result_calls: fingerprints_enabled.then_some(repeated_result_calls),
        repeated_read_calls: fingerprints_enabled.then_some(repeated_read_calls),
    }
}

/// Sanitize and deduplicate caller-requested comparison window sizes.
pub fn normalize_windows(requested: &[u64], include_defaults: bool) -> Vec<u64> {
    let mut out: Vec<u64> = requested
        .iter()
        .copied()
        .filter(|&w| w > 0)
        .map(|w| w.min(MAX_COMPARISON_WINDOW))
        .collect();
    if out.is_empty() && include_defaults {
        out.extend_from_slice(&DEFAULT_COMPARISON_WINDOWS);
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Result of a bounded incremental poll pass over an [`AuthorizedTranscriptSource`].
pub struct PollOutcome {
    pub cursor: Cursor,
    pub state: ContextObservationState,
    pub batches_polled: usize,
    pub events_observed: usize,
    pub bytes_read: u64,
    pub more: bool,
}

/// Poll at most `max_batches` bounded slices from `authorized`, leaving the
/// caller's committed `(cursor, state)` untouched if any error or reset occurs.
pub fn poll_bounded(
    authorized: &AuthorizedTranscriptSource,
    cursor: &Cursor,
    state: &ContextObservationState,
    limits: Limits,
    max_batches: usize,
    cancel: impl Fn() -> bool,
    now: DateTime<Utc>,
) -> Result<PollOutcome, agentamer::transcript::Error> {
    let reader = Transcript::open(authorized.source.clone())?;
    let mut next_cursor = cursor.clone();
    let mut next_state = state.clone();
    next_state.runtime = authorized.identity.runtime;
    next_state.fingerprints_enabled = authorized.source_identity.fingerprints_enabled;

    let budget = max_batches.max(1);
    let mut batches_polled = 0usize;
    let mut events_observed = 0usize;
    let mut bytes_read = 0u64;
    let mut more = false;

    for idx in 0..budget {
        if idx > 0 && cancel() {
            more = true;
            break;
        }
        let batch = reader.poll(&next_cursor, limits)?;
        batches_polled += 1;
        bytes_read = bytes_read.saturating_add(batch.bytes_read);
        events_observed = events_observed.saturating_add(batch.events.len());
        for event in &batch.events {
            next_state.observe_event(event);
        }
        next_state.snapshot.pending = batch.pending;
        next_cursor = batch.next;
        more = batch.more;
        if !more {
            break;
        }
    }

    next_state.more_pending = more;
    next_state.last_observed_at = Some(now);

    Ok(PollOutcome {
        cursor: next_cursor,
        state: next_state,
        batches_polled,
        events_observed,
        bytes_read,
        more,
    })
}

/// Perform a full history scan from `Cursor::default()`, yielding between
/// batches if `cancel()` requests early termination.
pub fn scan_full(
    authorized: &AuthorizedTranscriptSource,
    limits: Limits,
    cancel: impl Fn() -> bool,
    now: DateTime<Utc>,
) -> Result<PollOutcome, agentamer::transcript::Error> {
    let initial = ContextObservationState::new(
        authorized.identity.runtime,
        authorized.source_identity.fingerprints_enabled,
    );
    poll_bounded(
        authorized,
        &Cursor::default(),
        &initial,
        limits,
        usize::MAX,
        cancel,
        now,
    )
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}
