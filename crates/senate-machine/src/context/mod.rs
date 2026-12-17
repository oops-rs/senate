//! Authorized, metadata-only session context and compaction observability.
//!
//! Built on [`agentamer::transcript`]. Senate owns source authorization,
//! four-layer session identity binding, incremental scheduling, atomic SQLite
//! cursor/aggregate persistence, ACP + native reconciliation, retention, and
//! localized CLI/IPC presentation.
//!
//! Privacy invariant: user prompts, assistant replies, hidden reasoning, source
//! code, raw tool outputs, unredacted command arguments, tokens, credentials,
//! raw serialized cursors, and HMAC keys never enter observation records, logs,
//! diagnostics, IPC payloads, or CLI reports.

mod cursor;
pub mod observation;
pub mod reconcile;
pub mod source;
pub mod store;
pub mod summary;

pub use observation::{
    BoundaryObservationSource, BoundaryWindowComparison, CompactionBoundaryKind,
    CompactionBoundaryRecord, CompactionSummaryView, ContextObservationState,
    ContextUnavailableReason, ContextWindowView, CoverageState, DEFAULT_COMPARISON_WINDOWS,
    MAX_COMPARISON_WINDOW, ObservationQualityView, OccupancySource, PollOutcome,
    READER_STATE_VERSION, RequestActivityView, RequestWindowEntry, TokenUsageView,
    ToolActivityView, ToolCategory, ToolCategoryCounts, WindowStatsView, normalize_windows,
    poll_bounded, scan_full,
};
pub use reconcile::{
    AcpOccupancyRecord, ReconcileInput, SessionContextReport, SessionSeatMetadata, reconcile_report,
};
pub use source::{
    AuthorizedTranscriptSource, FileObservationStamp, ResolvedSessionSource,
    SessionIdentityBinding, TranscriptSourceIdentity, resolve_authorized_source, resolve_identity,
};
pub use store::{ON_DEMAND_MAX_BATCHES, RefreshOptions, observe_session, record_acp_occupancy};
pub use summary::{format_bytes, format_context_report, format_number};
#[cfg(test)]
mod shadow;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::{agy as agy_fixture, fixture as transcript_fixture};
