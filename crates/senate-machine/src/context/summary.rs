//! Localized context reports.
use chrono::{DateTime, Utc};
use senate_core::Locale;

use super::observation::{
    BoundaryWindowComparison, CompactionBoundaryKind, ContextUnavailableReason, CoverageState,
    OccupancySource, WindowStatsView,
};
use super::reconcile::SessionContextReport;

use crate::terminal::{self, Terminal};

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
        ContextUnavailableReason::CatchingUp => locale.pick("正在重建", "rebuilding"),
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
                report
                    .compaction
                    .requests_since_last_boundary
                    .map_or_else(unknown, format_number),
                format_number(report.requests.observed_requests)
            ),
            Locale::En => format!(
                "{} since last boundary ({} total)",
                report
                    .compaction
                    .requests_since_last_boundary
                    .map_or_else(unknown, format_number),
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
        if has_boundary {
            let recent = format_bytes(report.compaction.tool_output_bytes_since_last_boundary);
            base = match locale {
                Locale::En => format!("{recent} since last boundary ({base} total)"),
                Locale::Zh => format!("距上次边界 {recent}（总计 {base}）"),
            };
        }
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

    if report.quality.dedup_limited {
        coverage_text.push_str(locale.pick("（超出去重范围）", " (deduplication limit reached)"));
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
            locale.pick("窗口容量", "Capacity"),
            report
                .context
                .capacity_tokens
                .map_or_else(unknown, format_number),
        ),
        (
            locale.pick("最近请求输入", "Last input"),
            report
                .requests
                .last_request
                .and_then(|u| u.input)
                .map_or_else(unknown, format_number),
        ),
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
    if terminal.is_none() {
        out = rows
            .iter()
            .map(|(label, value)| format!("{label}: {}\n", terminal::printable(value)))
            .collect();
    }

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
                    b.requests_before.map_or_else(unknown, format_number),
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
