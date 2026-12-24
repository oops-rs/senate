//! Reconciliation between live ACP context occupancy and native transcript
//! request observations.
//!
//! Precedence and isolation rules:
//! 1. Live ACP occupancy (`AcpOccupancyRecord`) describes current context-window
//!    usage (`used / size`) only. It is never added to observed request counts
//!    or cumulative token usage, and replayed ACP events are never treated as
//!    newly incurred usage.
//! 2. When a valid `AcpOccupancyRecord` matches the session's current
//!    `(logical_session_id, incarnation)` and does not conflict with
//!    `native_session_id`, it takes precedence for `context` occupancy while
//!    native transcript aggregates independently populate `request_activity`,
//!    `compaction`, and `tool_activity`.
//! 3. Native request sizes never establish live occupancy.

use chrono::{DateTime, Utc};
use senate_core::{CommitteeId, SenatorName};
use serde::{Deserialize, Serialize};

use super::observation::{
    BoundaryWindowComparison, CompactionSummaryView, ContextObservationState,
    ContextUnavailableReason, ContextWindowView, CoverageState, ObservationQualityView,
    OccupancySource, RequestActivityView, TokenUsageView, ToolActivityView, WindowStatsView,
    normalize_windows,
};
use super::source::SessionIdentityBinding;
use crate::config::ContextConfig;
use crate::session::Runtime;

/// Live context-window occupancy reported by an ACP session (`usage_update`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpOccupancyRecord {
    pub logical_session_id: String,
    pub incarnation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    pub used_tokens: u64,
    pub window_size_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub observed_at: DateTime<Utc>,
}

impl AcpOccupancyRecord {
    /// Whether this ACP occupancy observation belongs to `identity` without
    /// crossing execution incarnations or mismatched native conversation IDs.
    pub fn matches_identity(&self, identity: &SessionIdentityBinding) -> bool {
        if self.logical_session_id != identity.logical_session_id
            || self.incarnation != identity.incarnation
        {
            return false;
        }
        match (&self.native_session_id, &identity.native_session_id) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
    }
}

/// Additive, version-compatible session context inspection report suitable for
/// `senate context` CLI output and future macOS/iOS presentation.
///
/// Contains zero raw transcript text, command arguments, filesystem paths,
/// serialized cursors, HMAC keys, or raw fingerprint digests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionContextReport {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    pub incarnation: u64,
    pub runtime: Runtime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub senator: Option<SenatorName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committee: Option<CommitteeId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub chair: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub live: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hibernated: bool,
    pub context: ContextWindowView,
    pub requests: RequestActivityView,
    pub compaction: CompactionSummaryView,
    pub tools: ToolActivityView,
    pub quality: ObservationQualityView,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_windows: Vec<WindowStatsView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boundary_comparisons: Vec<BoundaryWindowComparison>,
}

/// Metadata about the session's Senate seat attached to [`SessionContextReport`].
#[derive(Debug, Clone, Default)]
pub struct SessionSeatMetadata {
    pub senator: Option<SenatorName>,
    pub display_name: Option<String>,
    pub committee: Option<CommitteeId>,
    pub chair: bool,
    pub live: bool,
    pub hibernated: bool,
}

/// Inputs for reconciling native transcript aggregates and live ACP occupancy.
pub struct ReconcileInput<'a> {
    pub identity: &'a SessionIdentityBinding,
    pub seat: SessionSeatMetadata,
    pub config: ContextConfig,
    pub native: Option<&'a ContextObservationState>,
    pub acp: Option<&'a AcpOccupancyRecord>,
    pub unavailable_reason: Option<ContextUnavailableReason>,
    pub discontinuities: u64,
    pub last_discontinuity_at: Option<DateTime<Utc>>,
    pub include_history: bool,
    pub requested_windows: &'a [u64],
}

/// Reconcile native transcript state and live ACP occupancy into a unified
/// [`SessionContextReport`] without double-counting or fabricating unknown
/// values.
pub fn reconcile_report(input: ReconcileInput<'_>) -> SessionContextReport {
    let identity = input.identity;
    if !input.config.enabled {
        return SessionContextReport {
            session_id: identity.logical_session_id.clone(),
            native_session_id: None,
            incarnation: identity.incarnation,
            runtime: identity.runtime,
            senator: input.seat.senator,
            display_name: input.seat.display_name,
            committee: input.seat.committee,
            chair: input.seat.chair,
            live: input.seat.live,
            hibernated: input.seat.hibernated,
            context: ContextWindowView::default(),
            requests: RequestActivityView::default(),
            compaction: CompactionSummaryView::default(),
            tools: ToolActivityView::default(),
            quality: ObservationQualityView {
                coverage: CoverageState::Disabled,
                unavailable_reason: Some(ContextUnavailableReason::Disabled),
                discontinuities: input.discontinuities,
                last_discontinuity_at: input.last_discontinuity_at,
                ..ObservationQualityView::default()
            },
            recent_windows: Vec::new(),
            boundary_comparisons: Vec::new(),
        };
    }

    let valid_acp = input.acp.filter(|acp| {
        acp.window_size_tokens > 0
            && acp.matches_identity(identity)
            && input
                .native
                .and_then(|n| n.snapshot.session_id.as_ref())
                .zip(acp.native_session_id.as_ref())
                .is_none_or(|(native_id, acp_id)| native_id == acp_id)
    });

    let native_session_id = if identity.runtime == Runtime::Acp {
        None
    } else {
        identity.native_session_id.clone()
    };
    let historical = valid_acp
        .filter(|_| !input.seat.live)
        .map(|a| a.observed_at);
    let valid_acp = valid_acp.filter(|_| input.seat.live);
    let mut context = build_context_window(input.native, valid_acp);
    if context.observed_at.is_none() {
        context.observed_at = historical;
    }
    let requests = build_request_activity(input.native, valid_acp);
    let compaction = build_compaction_summary(input.native, input.include_history);
    let tools = build_tool_activity(input.native, input.config.fingerprints);

    let windows = normalize_windows(input.requested_windows, input.include_history);
    let (recent_windows, boundary_comparisons) = match (input.native, windows.is_empty()) {
        (Some(native), false) => (
            native.recent_windows(&windows),
            native.latest_boundary_comparisons(&windows),
        ),
        _ => (Vec::new(), Vec::new()),
    };

    let mut quality = build_quality(
        input.native,
        valid_acp,
        input.unavailable_reason,
        input.discontinuities,
        input.last_discontinuity_at,
    );

    quality.last_observed_at = quality.last_observed_at.max(historical);
    SessionContextReport {
        session_id: identity.logical_session_id.clone(),
        native_session_id,
        incarnation: identity.incarnation,
        runtime: identity.runtime,
        senator: input.seat.senator,
        display_name: input.seat.display_name,
        committee: input.seat.committee,
        chair: input.seat.chair,
        live: input.seat.live,
        hibernated: input.seat.hibernated,
        context,
        requests,
        compaction,
        tools,
        quality,
        recent_windows,
        boundary_comparisons,
    }
}

impl SessionContextReport {
    /// Also protect the CLI when an older daemon sends unfiltered labels.
    pub fn redact_private_labels(&mut self) {
        if self.runtime == Runtime::Acp {
            self.native_session_id = None;
            for b in self
                .compaction
                .last_boundary
                .iter_mut()
                .chain(&mut self.compaction.boundaries)
            {
                b.native_session_id = None;
            }
        }
        self.requests.model = self.requests.model.as_deref().and_then(safe_model);
    }
}

fn build_context_window(
    native: Option<&ContextObservationState>,
    acp: Option<&AcpOccupancyRecord>,
) -> ContextWindowView {
    let window_changes = native.map_or(0, |n| n.snapshot.window_changes);
    if let Some(acp) = acp {
        let cap = acp.window_size_tokens;
        let used = acp.used_tokens;
        return ContextWindowView {
            capacity_tokens: Some(cap),
            occupancy_tokens: Some(used),
            remaining_tokens: cap.checked_sub(used),
            occupancy_pct: (cap > 0).then_some((used as f64 / cap as f64) * 100.0),
            source: Some(OccupancySource::AcpLive),
            observed_at: Some(acp.observed_at),
            window_changes,
        };
    }

    let Some(native) = native else {
        return ContextWindowView::default();
    };
    let capacity = native.snapshot.context_window.filter(|&c| c > 0);
    ContextWindowView {
        capacity_tokens: capacity,
        observed_at: native.last_observed_at,
        window_changes,
        ..Default::default()
    }
}

fn safe_model(model: &str) -> Option<String> {
    let lower = model.to_ascii_lowercase();
    let reserved = [
        "secret",
        "token",
        "password",
        "credential",
        "bearer",
        "api_key",
        "api-key",
        "apikey",
        "http",
        "sk-",
        "sk_",
        "ghp_",
        "github_pat",
        "xox",
        "akia",
        "eyj",
        "private",
        "sentinel",
    ];
    (!model.is_empty()
        && !reserved.iter().any(|s| lower.contains(s))
        && !model.split(['.', '_', '-']).any(|s| s.len() > 24)
        && model.len() <= 100
        && model
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)))
    .then(|| model.to_owned())
}

fn build_request_activity(
    native: Option<&ContextObservationState>,
    acp: Option<&AcpOccupancyRecord>,
) -> RequestActivityView {
    let Some(native) = native else {
        return RequestActivityView {
            model: acp.and_then(|a| a.model.as_deref()).and_then(safe_model),
            ..RequestActivityView::default()
        };
    };
    let snap = &native.snapshot;
    RequestActivityView {
        observed_requests: snap.requests,
        incomplete_requests: snap.incomplete_requests,
        last_request: snap.last_request.map(TokenUsageView::from_agentamer),
        peak_input_tokens: snap.peak_input,
        recorded_cumulative: TokenUsageView::from_agentamer(snap.recorded),
        reported_cumulative: snap.reported.map(TokenUsageView::from_agentamer),
        cache_ratio: snap.cache_ratio(),
        counter_resets: snap.counter_resets,
        overflow: snap.overflow,
        model: snap
            .model
            .clone()
            .or_else(|| acp.and_then(|a| a.model.clone()))
            .as_deref()
            .and_then(safe_model),
        model_changes: snap.model_changes,
    }
}

fn build_compaction_summary(
    native: Option<&ContextObservationState>,
    include_history: bool,
) -> CompactionSummaryView {
    let Some(native) = native else {
        return CompactionSummaryView::default();
    };
    CompactionSummaryView {
        semantic_compactions: native.semantic_compactions,
        checkpoints: native.checkpoints,
        micro_compactions: native.micro_compactions,
        unknown_boundaries: native.unknown_boundaries,
        usage_since_last_boundary: if native.snapshot.order_uncertain
            || native.snapshot.overflow
            || native.boundaries.is_empty()
        {
            TokenUsageView::default()
        } else {
            native.usage_since_last_boundary
        },
        requests_since_last_boundary: (!native.snapshot.order_uncertain)
            .then_some(native.requests_since_last_boundary),
        tool_calls_since_last_boundary: native.tool_calls_since_last_boundary,
        tool_output_bytes_since_last_boundary: native.tool_output_bytes_since_last_boundary,
        last_boundary: native.boundaries.back().cloned(),
        boundaries: if include_history {
            native.boundaries.iter().cloned().collect()
        } else {
            Vec::new()
        },
    }
}

fn build_tool_activity(
    native: Option<&ContextObservationState>,
    config_fingerprints: bool,
) -> ToolActivityView {
    let Some(native) = native else {
        return ToolActivityView {
            fingerprints_enabled: config_fingerprints,
            ..ToolActivityView::default()
        };
    };
    let snap = &native.snapshot;
    let fp = native.fingerprints_enabled;
    ToolActivityView {
        tool_calls: snap.tool_calls,
        tool_results: snap.tool_results,
        failed_results: snap.failed_results,
        interrupted_results: native.interrupted_results,
        argument_bytes: snap.volume.arguments,
        result_bytes: snap.volume.results,
        categories: native.categories,
        fingerprints_enabled: fp,
        repeated_result_calls: fp.then_some(native.repeated_result_calls),
        repeated_result_bytes: fp.then_some(native.repeated_result_bytes),
        repeated_read_calls: fp.then_some(native.repeated_read_calls),
        repeated_read_equal_results: fp.then_some(native.repeated_read_equal_results),
        repeated_read_changed_results: fp.then_some(native.repeated_read_changed_results),
    }
}

fn build_quality(
    native: Option<&ContextObservationState>,
    acp: Option<&AcpOccupancyRecord>,
    unavailable_reason: Option<ContextUnavailableReason>,
    discontinuities: u64,
    last_discontinuity_at: Option<DateTime<Utc>>,
) -> ObservationQualityView {
    let acp_live_present = acp.is_some();
    let native_transcript_present = native.is_some();

    match (native, acp) {
        (None, None) => ObservationQualityView {
            coverage: CoverageState::Unavailable,
            unavailable_reason: Some(
                unavailable_reason.unwrap_or(ContextUnavailableReason::NoTranscriptSource),
            ),
            discontinuities,
            last_discontinuity_at,
            acp_live_present: false,
            native_transcript_present: false,
            ..ObservationQualityView::default()
        },
        (None, Some(acp)) => ObservationQualityView {
            coverage: CoverageState::Partial,
            unavailable_reason,
            last_observed_at: Some(acp.observed_at),
            discontinuities,
            last_discontinuity_at,
            acp_live_present: true,
            native_transcript_present: false,
            ..ObservationQualityView::default()
        },
        (Some(native), _) => {
            let snap = &native.snapshot;
            let last_observed_at = match (native.last_observed_at, acp.map(|a| a.observed_at)) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            let missing_usage = native.missing_usage || !native.unresolved.is_empty();
            let partial = unavailable_reason.is_some()
                || native.dedup_limited
                || native.missing_timestamp
                || missing_usage
                || snap.requests == 0
                || snap.incomplete_requests > 0
                || snap.diagnostics > 0
                || snap.pending
                || native.more_pending
                || snap.order_uncertain
                || snap.excluded > 0
                || snap.volume.missing > 0
                || snap.overflow;
            ObservationQualityView {
                coverage: if partial {
                    CoverageState::Partial
                } else {
                    CoverageState::Complete
                },
                unavailable_reason,
                last_observed_at,
                last_activity_at: snap.last_activity.clone(),
                last_discontinuity_at,
                discontinuities,
                pending_tail: snap.pending,
                more_pending: native.more_pending,
                order_uncertain: snap.order_uncertain,
                diagnostics_count: snap.diagnostics,
                missing_timestamp: native.missing_timestamp,
                dedup_limited: native.dedup_limited,
                missing_usage: missing_usage || snap.requests == 0 || snap.incomplete_requests > 0,
                sidechain_excluded: snap.excluded,
                missing_volume_events: snap.volume.missing,
                acp_live_present,
                native_transcript_present,
            }
        }
    }
}
