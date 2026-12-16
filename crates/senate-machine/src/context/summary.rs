//! Shadow differential statistics comparison and localized report formatting.
//!
//! Compares Senate's existing `stats/scan.rs` + `timeline` reader against
//! [`agentamer::transcript`] on isolated fixtures without touching live
//! `session-search.sqlite` or `state.db` tables, and renders
//! [`SessionContextReport`] for `senate context`.

use std::path::Path;

use agentamer::transcript::{Cursor, Limits, Source, Transcript};
use chrono::{DateTime, Utc};
use senate_core::Locale;
use serde::{Deserialize, Serialize};

use super::observation::{
    BoundaryWindowComparison, CompactionBoundaryKind, ContextObservationState,
    ContextUnavailableReason, CoverageState, OccupancySource, WindowStatsView,
};
use super::reconcile::SessionContextReport;
use crate::session::Runtime;
use crate::terminal::{self, Terminal};

/// Documented semantic or defect difference detected during shadow comparison
/// between `stats/scan.rs` and `agentamer::transcript`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShadowAccountingDifference {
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

    let input_matches = rec_in.unwrap_or(0) == legacy.input_tokens;
    let output_matches = rec_out.unwrap_or(0) == legacy.output_tokens;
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

/// Format an integer with ASCII thousands separators (`152,840`).
pub fn format_number(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (digits.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Format byte volume in human-readable B / KiB / MiB / GiB.
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MIB {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else if (bytes as f64) < GIB {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else {
        format!("{:.2} GiB", bytes as f64 / GIB)
    }
}

fn format_elapsed(since: DateTime<Utc>, now: DateTime<Utc>, locale: Locale) -> String {
    let secs = (now - since).num_seconds().max(0);
    let suffix = locale.pick("前", " ago");
    if secs < 60 {
        format!("{secs}s{suffix}")
    } else if secs < 3600 {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("{mins}m{suffix}")
        } else {
            format!("{mins}m {rem}s{suffix}")
        }
    } else if secs < 86_400 {
        let hours = secs / 3600;
        let mins = (secs % 3600) / 60;
        if mins == 0 {
            format!("{hours}h{suffix}")
        } else {
            format!("{hours}h {mins}m{suffix}")
        }
    } else {
        let days = secs / 86_400;
        let hours = (secs % 86_400) / 3600;
        if hours == 0 {
            format!("{days}d{suffix}")
        } else {
            format!("{days}d {hours}h{suffix}")
        }
    }
}

fn format_timestamp_str(raw: &str, now: DateTime<Utc>, locale: Locale) -> String {
    match DateTime::parse_from_rfc3339(raw) {
        Ok(parsed) => format_elapsed(parsed.with_timezone(&Utc), now, locale),
        Err(_) => raw.to_owned(),
    }
}

fn coverage_label(coverage: CoverageState, locale: Locale) -> &'static str {
    match coverage {
        CoverageState::Complete => locale.pick("完整", "Complete"),
        CoverageState::Partial => locale.pick("部分", "Partial"),
        CoverageState::Unavailable => locale.pick("不可用", "Unavailable"),
        CoverageState::Disabled => locale.pick("已禁用", "Disabled"),
    }
}

fn unavailable_reason_label(reason: ContextUnavailableReason, locale: Locale) -> &'static str {
    match reason {
        ContextUnavailableReason::Disabled => {
            locale.pick("已在 [context] 配置中禁用", "disabled in [context] config")
        }
        ContextUnavailableReason::NoTranscriptSource => {
            locale.pick("无本地对话源文件", "no native transcript source")
        }
        ContextUnavailableReason::NativeAcpOnly => locale.pick(
            "ACP 会话尚无实时上下文占用上报",
            "ACP session without live occupancy report",
        ),
        ContextUnavailableReason::MissingIdentity => {
            locale.pick("缺少原生会话标识", "missing native session identity")
        }
        ContextUnavailableReason::SourceUnavailable => {
            locale.pick("源文件不存在或不可读", "source missing or unreadable")
        }
        ContextUnavailableReason::UnsupportedSchema => {
            locale.pick("不支持的原生记录格式", "unsupported native format")
        }
        ContextUnavailableReason::SessionMismatch => {
            locale.pick("原生会话标识不匹配", "native session mismatch")
        }
        ContextUnavailableReason::Busy => locale.pick("数据库正忙", "source busy"),
    }
}

fn boundary_kind_label(kind: CompactionBoundaryKind, locale: Locale) -> &'static str {
    match kind {
        CompactionBoundaryKind::Full => locale.pick("语义压缩", "compaction"),
        CompactionBoundaryKind::Checkpoint => locale.pick("检查点", "checkpoint"),
        CompactionBoundaryKind::Micro => locale.pick("微压缩", "micro"),
        CompactionBoundaryKind::Unknown => locale.pick("未知边界", "unknown"),
    }
}

/// Render [`SessionContextReport`] in compact human-readable form using
/// Senate's localized [`terminal::fields`] and [`terminal::table`] conventions.
pub fn format_context_report(
    report: &SessionContextReport,
    include_history: bool,
    terminal: Option<Terminal>,
    now: DateTime<Utc>,
    locale: Locale,
) -> String {
    let unknown = || locale.pick("未知", "Unknown").to_owned();

    let mut session_label = report
        .display_name
        .clone()
        .or_else(|| report.senator.as_ref().map(ToString::to_string))
        .unwrap_or_else(|| report.session_id.clone());
    if report.chair {
        session_label.push_str(locale.pick(" (主席)", " (chair)"));
    }
    if report.hibernated {
        session_label.push_str(locale.pick(" [休眠]", " [hibernated]"));
    }

    let model_text = report.requests.model.clone().unwrap_or_else(unknown);

    let context_text = match (
        report.context.occupancy_tokens,
        report.context.capacity_tokens,
        report.context.occupancy_pct,
    ) {
        (Some(used), Some(cap), Some(pct)) => {
            let source_note = match report.context.source {
                Some(OccupancySource::AcpLive) => locale.pick(" [ACP 实时]", " [ACP live]"),
                Some(OccupancySource::LastRequestInput) => {
                    locale.pick(" [最近请求输入]", " [last request]")
                }
                None => "",
            };
            format!(
                "{} / {}  ({pct:.1}%){source_note}",
                format_number(used),
                format_number(cap)
            )
        }
        _ => unknown(),
    };

    let observed_usage_text = if !report.quality.native_transcript_present {
        unknown()
    } else {
        let mut parts = Vec::new();
        if let Some(inp) = report.requests.recorded_cumulative.input {
            parts.push(format!(
                "{} {}",
                format_number(inp),
                locale.pick("输入", "in")
            ));
        }
        if let Some(cached) = report.requests.recorded_cumulative.cached_input {
            parts.push(format!(
                "{} {}",
                format_number(cached),
                locale.pick("缓存命中", "cached")
            ));
        }
        if let Some(out) = report.requests.recorded_cumulative.output {
            parts.push(format!(
                "{} {}",
                format_number(out),
                locale.pick("输出", "out")
            ));
        }
        if parts.is_empty() {
            if report.requests.observed_requests == 0 {
                locale
                    .pick("0 已观测请求", "0 observed requests")
                    .to_owned()
            } else {
                unknown()
            }
        } else {
            format!(
                "{} ({})",
                parts.join(" · "),
                locale.pick("仅观测值，非账单", "observed, not billing")
            )
        }
    };

    let compactions_text = if !report.quality.native_transcript_present {
        unknown()
    } else {
        let c = &report.compaction;
        let mut parts = vec![format!(
            "{} {}",
            c.semantic_compactions,
            locale.pick("语义压缩", "observed")
        )];
        if c.checkpoints > 0 {
            parts.push(format!(
                "{} {}",
                c.checkpoints,
                locale.pick("检查点", "checkpoints")
            ));
        }
        if c.micro_compactions > 0 {
            parts.push(format!(
                "{} {}",
                c.micro_compactions,
                locale.pick("微压缩", "micro")
            ));
        }
        parts.join(", ")
    };

    let has_boundary = report.compaction.last_boundary.is_some();
    let last_boundary_text = match &report.compaction.last_boundary {
        Some(b) => {
            let when = b
                .timestamp
                .as_deref()
                .map(|ts| format_timestamp_str(ts, now, locale))
                .unwrap_or_else(|| format!("pos {}", b.position));
            format!("{} ({})", when, boundary_kind_label(b.kind, locale))
        }
        None if report.quality.native_transcript_present => locale.pick("无", "None").to_owned(),
        None => unknown(),
    };

    let requests_text = if !report.quality.native_transcript_present {
        unknown()
    } else if has_boundary {
        match locale {
            Locale::Zh => format!(
                "距上次边界 {}（总计 {}）",
                format_number(report.compaction.requests_since_last_boundary),
                format_number(report.requests.observed_requests)
            ),
            Locale::En => format!(
                "{} since last boundary ({} total)",
                format_number(report.compaction.requests_since_last_boundary),
                format_number(report.requests.observed_requests)
            ),
        }
    } else {
        format!(
            "{} {}",
            format_number(report.requests.observed_requests),
            locale.pick("已观测", "observed")
        )
    };

    let tools_text = if !report.quality.native_transcript_present {
        unknown()
    } else if has_boundary {
        match locale {
            Locale::Zh => format!(
                "距上次边界 {}（总计 {}）",
                format_number(report.compaction.tool_calls_since_last_boundary),
                format_number(report.tools.tool_calls)
            ),
            Locale::En => format!(
                "{} since last boundary ({} total)",
                format_number(report.compaction.tool_calls_since_last_boundary),
                format_number(report.tools.tool_calls)
            ),
        }
    } else {
        format_number(report.tools.tool_calls)
    };

    let tool_output_text = if !report.quality.native_transcript_present {
        unknown()
    } else {
        let mut base = format_bytes(report.tools.result_bytes);
        if let (Some(rep_calls), Some(rep_bytes)) = (
            report.tools.repeated_result_calls,
            report.tools.repeated_result_bytes,
        ) {
            let detail = match locale {
                Locale::Zh => format!(
                    "（重复输出 {} 次 / {}）",
                    format_number(rep_calls),
                    format_bytes(rep_bytes)
                ),
                Locale::En => format!(
                    " ({} repeated / {})",
                    format_number(rep_calls),
                    format_bytes(rep_bytes)
                ),
            };
            base.push_str(&detail);
        }
        base
    };

    let mut coverage_text = coverage_label(report.quality.coverage, locale).to_owned();
    if let Some(reason) = report.quality.unavailable_reason {
        coverage_text.push_str(" (");
        coverage_text.push_str(unavailable_reason_label(reason, locale));
        coverage_text.push(')');
    } else if report.quality.discontinuities > 0 {
        let note = match locale {
            Locale::Zh => format!("（源重置 {} 次）", report.quality.discontinuities),
            Locale::En => format!(" ({} source resets)", report.quality.discontinuities),
        };
        coverage_text.push_str(&note);
    }

    let updated_text = report
        .quality
        .last_observed_at
        .map(|at| format_elapsed(at, now, locale))
        .unwrap_or_else(unknown);

    let rows = [
        (locale.pick("会话", "Session"), session_label),
        (
            locale.pick("运行时", "Harness"),
            report.runtime.as_str().to_owned(),
        ),
        (locale.pick("模型", "Model"), model_text),
        (locale.pick("上下文", "Context"), context_text),
        (
            locale.pick("观测用量", "Observed usage"),
            observed_usage_text,
        ),
        (locale.pick("压缩边界", "Compactions"), compactions_text),
        (locale.pick("最近边界", "Last boundary"), last_boundary_text),
        (locale.pick("请求数", "Requests"), requests_text),
        (locale.pick("工具调用", "Tool calls"), tools_text),
        (locale.pick("工具输出", "Tool output"), tool_output_text),
        (locale.pick("覆盖度", "Coverage"), coverage_text),
        (locale.pick("更新时间", "Updated"), updated_text),
    ];

    let mut out = terminal::fields(terminal, &rows);

    if include_history && !report.compaction.boundaries.is_empty() {
        out.push('\n');
        let headers = [
            "#",
            locale.pick("类型", "KIND"),
            locale.pick("时间", "TIME"),
            locale.pick("前输入", "BEFORE"),
            locale.pick("后输入", "AFTER"),
            locale.pick("段内请求", "REQS"),
            locale.pick("段内工具", "TOOLS"),
            locale.pick("工具输出", "OUTPUT"),
        ];
        let table_rows: Vec<Vec<String>> = report
            .compaction
            .boundaries
            .iter()
            .map(|b| {
                vec![
                    b.ordinal.to_string(),
                    boundary_kind_label(b.kind, locale).to_owned(),
                    b.timestamp
                        .as_deref()
                        .map(|ts| format_timestamp_str(ts, now, locale))
                        .unwrap_or_else(|| "-".to_owned()),
                    b.before_input_tokens
                        .map_or_else(|| "-".to_owned(), format_number),
                    b.after_input_tokens
                        .map_or_else(|| "-".to_owned(), format_number),
                    format_number(b.requests_before),
                    format_number(b.tool_calls_before),
                    format_bytes(b.tool_output_bytes_before),
                ]
            })
            .collect();
        out.push_str(&terminal::table(terminal, &headers, &table_rows));
    }

    if !report.boundary_comparisons.is_empty() {
        out.push('\n');
        out.push_str(&format_boundary_comparisons(
            &report.boundary_comparisons,
            terminal,
            locale,
        ));
    } else if !report.recent_windows.is_empty() {
        out.push('\n');
        out.push_str(&format_recent_windows(
            &report.recent_windows,
            terminal,
            locale,
        ));
    }

    out
}

fn format_boundary_comparisons(
    comparisons: &[BoundaryWindowComparison],
    terminal: Option<Terminal>,
    locale: Locale,
) -> String {
    let headers = [
        locale.pick("窗口", "WINDOW"),
        locale.pick("阶段", "PHASE"),
        locale.pick("观测请求", "REQS"),
        locale.pick("输入", "INPUT"),
        locale.pick("工具", "TOOLS"),
        locale.pick("读取/搜索", "READS"),
        locale.pick("工具输出", "OUTPUT"),
        locale.pick("重复读取", "REP READS"),
    ];
    let mut rows = Vec::with_capacity(comparisons.len() * 2);
    for cmp in comparisons {
        for (phase, win) in [
            (locale.pick("边界前", "before"), &cmp.before),
            (locale.pick("边界后", "after"), &cmp.after),
        ] {
            rows.push(vec![
                format!("{}r (#{})", cmp.window_requests, cmp.boundary_ordinal),
                phase.to_owned(),
                format_number(win.observed_requests),
                win.input_tokens
                    .map_or_else(|| "-".to_owned(), format_number),
                format_number(win.tool_calls),
                format_number(win.read_calls),
                format_bytes(win.tool_result_bytes),
                win.repeated_read_calls
                    .map_or_else(|| "-".to_owned(), format_number),
            ]);
        }
    }
    terminal::table(terminal, &headers, &rows)
}

fn format_recent_windows(
    windows: &[WindowStatsView],
    terminal: Option<Terminal>,
    locale: Locale,
) -> String {
    let headers = [
        locale.pick("最近窗口", "RECENT WINDOW"),
        locale.pick("观测请求", "REQS"),
        locale.pick("输入", "INPUT"),
        locale.pick("工具", "TOOLS"),
        locale.pick("读取/搜索", "READS"),
        locale.pick("工具输出", "OUTPUT"),
        locale.pick("重复读取", "REP READS"),
    ];
    let rows: Vec<Vec<String>> = windows
        .iter()
        .map(|win| {
            vec![
                format!("{}r", win.window_requests),
                format_number(win.observed_requests),
                win.input_tokens
                    .map_or_else(|| "-".to_owned(), format_number),
                format_number(win.tool_calls),
                format_number(win.read_calls),
                format_bytes(win.tool_result_bytes),
                win.repeated_read_calls
                    .map_or_else(|| "-".to_owned(), format_number),
            ]
        })
        .collect();
    terminal::table(terminal, &headers, &rows)
}
