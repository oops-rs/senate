//! Differential comparison on bounded test fixtures only.
use super::observation::ContextObservationState;
use crate::session::Runtime;
use agentamer::transcript::{Cursor, Limits, Source, Transcript};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Documented semantic or defect difference detected during shadow comparison
/// between `stats/scan.rs` and `agentamer::transcript`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShadowAccountingDifference {
    MissingUsageCoverage,
    /// Codex total-only `token_count` snapshot charged in legacy `stats::Scan`
    /// while `agentamer` records `reported` totals with 0 observed requests.
    CodexTotalOnlySnapshot,
    /// Codex cumulative counter reset ignored without rebasing in legacy
    /// `stats::Scan` while `agentamer` tracks `counter_resets` and per-request usage.
    CodexCounterReset,
    /// Codex foreign `thread_id` record filtered by `agentamer` but extracted
    /// before thread filtering in legacy `stats::Scan`.
    CodexForeignThreadOrInputDelta,
    /// Claude record missing cache creation/read fields assumed `0` in legacy
    /// `stats::Scan` while `agentamer` marks `incomplete_requests` with `input = None`.
    ClaudeMissingCacheComponent,
    /// Claude streaming `(requestId, message.id)` correlation vs legacy
    /// `message.id` `max()` merge or missing-timestamp skip.
    ClaudeStreamingOrTimestampDelta,
    /// Agy generation lacking its own timestamp uses linked-step timestamp
    /// fallback in legacy `stats::Scan`.
    AgyTimestampOrRevisionDelta,
    /// Legacy timeline counts multiple presentation notices (`compacted` +
    /// `context_compacted`, or `compact_boundary` + `isCompactSummary`) for one
    /// semantic compaction boundary.
    CompactionNoticesDeduplicated,
}

/// Side-by-side result of scanning one transcript source with both Senate's
/// legacy `stats::Scan` and `agentamer::transcript`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowStatsComparison {
    pub runtime: Runtime,
    pub legacy_input_tokens: u64,
    pub legacy_output_tokens: u64,
    pub legacy_token_points: u64,
    pub legacy_compaction_notices: u64,
    pub agentamer_recorded_input: Option<u64>,
    pub agentamer_recorded_output: Option<u64>,
    pub agentamer_reported_input: Option<u64>,
    pub agentamer_reported_output: Option<u64>,
    pub agentamer_observed_requests: u64,
    pub agentamer_incomplete_requests: u64,
    pub agentamer_counter_resets: u64,
    pub agentamer_semantic_compactions: u64,
    pub agentamer_checkpoints: u64,
    pub agentamer_micro_compactions: u64,
    pub agentamer_sidechains_excluded: u64,
    pub agentamer_diagnostics: u64,
    pub differences: Vec<ShadowAccountingDifference>,
}

/// Compare Senate's authoritative `stats/scan.rs` path against
/// `agentamer::transcript` in memory without modifying any persistent store.
pub fn shadow_compare_stats(
    runtime: Runtime,
    path: &Path,
    expected_native_id: Option<&str>,
) -> anyhow::Result<ShadowStatsComparison> {
    anyhow::ensure!(
        matches!(runtime, Runtime::Codex | Runtime::Claude | Runtime::Agy),
        "shadow transcript comparison supports native Codex, Claude, and Agy sources"
    );
    anyhow::ensure!(
        path.metadata()?.len() <= 16 << 20,
        "oversized shadow fixture"
    );
    let legacy = crate::timeline::legacy_stats_and_notices(runtime, path)?;

    let mut source = match runtime {
        Runtime::Codex => Source::codex(path),
        Runtime::Claude => Source::claude(path),
        Runtime::Agy => Source::agy_database(path),
        Runtime::Acp => anyhow::bail!("ACP projection files are not native transcripts"),
    };
    if let Some(id) = expected_native_id {
        source = source.expect_session(id);
    }

    let reader =
        Transcript::open(source).map_err(|e| anyhow::anyhow!("opening transcript: {e}"))?;
    let mut cursor = Cursor::default();
    let mut state = ContextObservationState::new(runtime, false);
    loop {
        let batch = reader
            .poll(&cursor, Limits::default())
            .map_err(|e| anyhow::anyhow!("polling transcript: {e}"))?;
        for event in &batch.events {
            state.observe_event(event);
        }
        cursor = batch.next;
        if !batch.more {
            break;
        }
    }

    let snap = &state.snapshot;
    let rec_in = snap.recorded.input;
    let rec_out = snap.recorded.output;
    let rep_in = snap.reported.and_then(|u| u.input);
    let rep_out = snap.reported.and_then(|u| u.output);

    let mut differences = Vec::new();
    let total_boundaries = state.semantic_compactions + state.checkpoints + state.micro_compactions;
    if legacy.compaction_notices != total_boundaries {
        differences.push(ShadowAccountingDifference::CompactionNoticesDeduplicated);
    }

    if rec_in.is_none() || rec_out.is_none() {
        differences.push(ShadowAccountingDifference::MissingUsageCoverage);
    }
    let input_matches = rec_in == Some(legacy.input_tokens);
    let output_matches = rec_out == Some(legacy.output_tokens);
    if !input_matches || !output_matches {
        match runtime {
            Runtime::Codex => {
                if snap.requests == 0 && rep_in.is_some() && legacy.input_tokens > 0 {
                    differences.push(ShadowAccountingDifference::CodexTotalOnlySnapshot);
                } else if snap.counter_resets > 0 {
                    differences.push(ShadowAccountingDifference::CodexCounterReset);
                } else {
                    differences.push(ShadowAccountingDifference::CodexForeignThreadOrInputDelta);
                }
            }
            Runtime::Claude => {
                if snap.incomplete_requests > 0 && rec_in.is_none() {
                    differences.push(ShadowAccountingDifference::ClaudeMissingCacheComponent);
                } else {
                    differences.push(ShadowAccountingDifference::ClaudeStreamingOrTimestampDelta);
                }
            }
            Runtime::Agy => {
                differences.push(ShadowAccountingDifference::AgyTimestampOrRevisionDelta);
            }
            Runtime::Acp => {}
        }
    }

    Ok(ShadowStatsComparison {
        runtime,
        legacy_input_tokens: legacy.input_tokens,
        legacy_output_tokens: legacy.output_tokens,
        legacy_token_points: legacy.token_points,
        legacy_compaction_notices: legacy.compaction_notices,
        agentamer_recorded_input: rec_in,
        agentamer_recorded_output: rec_out,
        agentamer_reported_input: rep_in,
        agentamer_reported_output: rep_out,
        agentamer_observed_requests: snap.requests,
        agentamer_incomplete_requests: snap.incomplete_requests,
        agentamer_counter_resets: snap.counter_resets,
        agentamer_semantic_compactions: state.semantic_compactions,
        agentamer_checkpoints: state.checkpoints,
        agentamer_micro_compactions: state.micro_compactions,
        agentamer_sidechains_excluded: snap.excluded,
        agentamer_diagnostics: snap.diagnostics,
        differences,
    })
}
