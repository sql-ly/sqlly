//! ClickHouse live progress and finished runtime telemetry formatting for
//! [`ResultsView`]. Pure formatting helpers keep unit tests free of GPUI
//! windows.

use gpui::{ClipboardItem, Context, IntoElement, ParentElement, Styled, div, px};
use gpui_component::Sizable;
use gpui_component::button::Button;
use sqlly_core::{DatabaseType, ServerStatistics};

use super::{ResultsView, ResultsViewEvent};
use crate::theme::Theme;
use crate::tooltip::AppTooltip;

pub(crate) fn format_compact_count(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub(crate) fn format_compact_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_compact_elapsed(ms: Option<f64>) -> String {
    let ms = ms.unwrap_or(0.0).max(0.0);
    if ms >= 1_000.0 {
        format!("{:.1}s", ms / 1_000.0)
    } else {
        format!("{:.0}ms", ms)
    }
}

fn short_query_id(qid: &str) -> String {
    let trimmed = qid.trim();
    if trimmed.chars().count() <= 12 {
        trimmed.to_string()
    } else {
        let head: String = trimmed.chars().take(8).collect();
        format!("{head}…")
    }
}

/// Format the live or finished ClickHouse scan summary from [`ServerStatistics`].
pub(crate) fn format_clickhouse_telemetry_summary(
    stats: &ServerStatistics,
    is_running: bool,
) -> Option<String> {
    let has_activity = stats.rows_scanned.is_some()
        || stats.bytes_scanned.is_some()
        || stats.peak_memory_bytes.is_some()
        || stats.rows_written.is_some();
    if !has_activity {
        return None;
    }

    let rows = format_compact_count(stats.rows_scanned.unwrap_or(0));
    let bytes = format_compact_bytes(stats.bytes_scanned.unwrap_or(0));
    let elapsed = format_compact_elapsed(stats.server_duration_ms);

    if is_running {
        if let (Some(scanned), Some(total)) = (stats.rows_scanned, stats.rows_total)
            && total > 0
        {
            let pct = ((scanned as f64 * 100.0) / (total as f64))
                .round()
                .clamp(0.0, 100.0) as u64;
            let pct_str = pct.to_string();
            let total_rows = format_compact_count(total);
            return Some(crate::localization::format(
                "results.clickhouse_telemetry.live_scanning_pct",
                &[
                    ("rows", &rows),
                    ("total_rows", &total_rows),
                    ("bytes", &bytes),
                    ("percent", &pct_str),
                    ("elapsed", &elapsed),
                ],
            ));
        }
        return Some(crate::localization::format(
            "results.clickhouse_telemetry.live_scanning",
            &[("rows", &rows), ("bytes", &bytes), ("elapsed", &elapsed)],
        ));
    }

    let memory = stats
        .peak_memory_bytes
        .map(format_compact_bytes)
        .unwrap_or_else(|| "—".to_string());
    let mut summary = crate::localization::format(
        "results.clickhouse_telemetry.finished_stats",
        &[("rows", &rows), ("bytes", &bytes), ("memory", &memory)],
    );
    if let Some(written_rows) = stats.rows_written
        && written_rows > 0
    {
        let w_rows = format_compact_count(written_rows);
        let w_bytes = format_compact_bytes(stats.bytes_written.unwrap_or(0));
        let written = crate::localization::format(
            "results.clickhouse_telemetry.written_stats",
            &[("rows", &w_rows), ("bytes", &w_bytes)],
        );
        summary.push_str(" · ");
        summary.push_str(&written);
    }
    Some(summary)
}

/// Merge a fresh `ServerStatistics` snapshot (e.g. from `system.query_log`)
/// monotonically onto an existing snapshot for the same ClickHouse run.
pub(crate) fn merge_clickhouse_statistics(
    existing: Option<&ServerStatistics>,
    incoming: ServerStatistics,
) -> ServerStatistics {
    let Some(prev) = existing else {
        return incoming;
    };
    if prev.request_id.is_some()
        && incoming.request_id.is_some()
        && prev.request_id != incoming.request_id
    {
        // A new statement started on the same results view: replace cleanly.
        return incoming;
    }
    let max_u64 = |a: Option<u64>, b: Option<u64>| match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    };
    let max_f64 = |a: Option<f64>, b: Option<f64>| match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    };
    ServerStatistics {
        request_id: incoming.request_id.or_else(|| prev.request_id.clone()),
        server_duration_ms: max_f64(prev.server_duration_ms, incoming.server_duration_ms),
        client_duration_ms: max_f64(prev.client_duration_ms, incoming.client_duration_ms),
        total_cpu_ms: max_f64(prev.total_cpu_ms, incoming.total_cpu_ms),
        peak_memory_bytes: max_u64(prev.peak_memory_bytes, incoming.peak_memory_bytes),
        extents_scanned: max_u64(prev.extents_scanned, incoming.extents_scanned),
        extents_total: max_u64(prev.extents_total, incoming.extents_total),
        rows_scanned: max_u64(prev.rows_scanned, incoming.rows_scanned),
        rows_total: max_u64(prev.rows_total, incoming.rows_total),
        bytes_scanned: max_u64(prev.bytes_scanned, incoming.bytes_scanned),
        rows_written: max_u64(prev.rows_written, incoming.rows_written),
        bytes_written: max_u64(prev.bytes_written, incoming.bytes_written),
        memory_cache_hits: max_u64(prev.memory_cache_hits, incoming.memory_cache_hits),
        memory_cache_misses: max_u64(prev.memory_cache_misses, incoming.memory_cache_misses),
        disk_cache_hits: max_u64(prev.disk_cache_hits, incoming.disk_cache_hits),
        disk_cache_misses: max_u64(prev.disk_cache_misses, incoming.disk_cache_misses),
        shards_hot_hit_bytes: max_u64(prev.shards_hot_hit_bytes, incoming.shards_hot_hit_bytes),
        shards_hot_miss_bytes: max_u64(prev.shards_hot_miss_bytes, incoming.shards_hot_miss_bytes),
        shards_cold_hit_bytes: max_u64(prev.shards_cold_hit_bytes, incoming.shards_cold_hit_bytes),
        shards_cold_miss_bytes: max_u64(
            prev.shards_cold_miss_bytes,
            incoming.shards_cold_miss_bytes,
        ),
        result_rows: max_u64(prev.result_rows, incoming.result_rows),
        result_bytes: max_u64(prev.result_bytes, incoming.result_bytes),
        raw_json: if incoming.raw_json.is_empty() {
            prev.raw_json.clone()
        } else {
            incoming.raw_json
        },
        // ClickHouse reports none of the warehouse billing figures.
        ..ServerStatistics::default()
    }
}

impl ResultsView {
    pub(crate) fn has_clickhouse_results(&self) -> bool {
        self.source_db_type == Some(DatabaseType::ClickHouse)
    }

    pub(crate) fn clickhouse_running_placeholder_label(&self) -> Option<String> {
        if !self.has_clickhouse_results() {
            return None;
        }
        let stats = self.server_statistics.as_ref()?;
        format_clickhouse_telemetry_summary(stats, true)
    }

    /// Merge enriched ClickHouse `query_log` runtime metrics onto the active run.
    pub fn apply_clickhouse_runtime_statistics(
        &mut self,
        stats: ServerStatistics,
        cx: &mut Context<Self>,
    ) {
        self.server_statistics = Some(merge_clickhouse_statistics(
            self.server_statistics.as_ref(),
            stats,
        ));
        cx.notify();
    }

    pub(super) fn render_clickhouse_status_telemetry(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if !self.has_clickhouse_results() {
            return None;
        }
        let stats = self.server_statistics.as_ref()?;
        let summary = format_clickhouse_telemetry_summary(stats, self.is_running);
        let query_id = stats.request_id.clone().filter(|id| !id.trim().is_empty());
        if summary.is_none() && query_id.is_none() {
            return None;
        }

        let is_running = self.is_running;
        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(Theme::scaled(6.0)));

        if let Some(text) = summary {
            row = row.child(
                div()
                    .text_color(if is_running {
                        Theme::accent()
                    } else {
                        Theme::text_dim()
                    })
                    .child(text),
            );
        }

        // Outlined, like Auto-refresh beside them: as ghosts the copy-ID and
        // query_log actions read as plain status text.
        if let Some(qid) = query_id {
            let copy_qid = qid.clone();
            let tooltip_qid = qid.clone();
            let short_id = short_query_id(&qid);
            row = row.child(
                Button::new("ch-copy-query-id")
                    .outline()
                    .xsmall()
                    .label(crate::localization::format(
                        "results.clickhouse_telemetry.copy_query_id",
                        &[("short_id", &short_id)],
                    ))
                    .app_tooltip(move |_window, cx| {
                        crate::app::tooltip_view(
                            crate::localization::format(
                                "results.clickhouse_telemetry.copy_query_id_tooltip",
                                &[("query_id", &tooltip_qid)],
                            ),
                            cx,
                        )
                    })
                    .on_click(cx.listener(move |_this, _ev, _window, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_qid.clone()));
                        cx.emit(ResultsViewEvent::ClickHouseQueryIdCopied {
                            query_id: copy_qid.clone(),
                        });
                    })),
            );

            if !is_running {
                let stats_qid = qid;
                row = row.child(
                    Button::new("ch-load-query-log-stats")
                        .outline()
                        .xsmall()
                        .label(crate::localization::text(
                            "results.clickhouse_telemetry.load_query_log_stats",
                        ))
                        .on_click(cx.listener(move |_this, _ev, _window, cx| {
                            cx.emit(ResultsViewEvent::ClickHouseQueryStatsRequested {
                                query_id: stats_qid.clone(),
                            });
                        })),
                );
            }
        }

        Some(row.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_and_finished_summaries_format_counts_bytes_pct_and_writes() {
        let mut stats = ServerStatistics {
            request_id: Some("sqlly-123".into()),
            rows_scanned: Some(1_500_000),
            rows_total: Some(3_000_000),
            bytes_scanned: Some(64 * 1024 * 1024),
            peak_memory_bytes: Some(128 * 1024 * 1024),
            ..Default::default()
        };

        let live = format_clickhouse_telemetry_summary(&stats, true).unwrap();
        assert!(live.contains("1.50M"), "got {live}");
        assert!(live.contains("64.0 MiB"), "got {live}");
        assert!(live.contains("50%"), "got {live}");

        stats.rows_written = Some(2_500);
        stats.bytes_written = Some(1024 * 1024);
        let done = format_clickhouse_telemetry_summary(&stats, false).unwrap();
        assert!(done.contains("1.50M"), "got {done}");
        assert!(done.contains("128.0 MiB"), "got {done}");
        assert!(done.contains("2.5K"), "got {done}");
    }

    #[test]
    fn merge_statistics_never_regresses_high_water_marks_for_same_query_id() {
        let live = ServerStatistics {
            request_id: Some("qid-1".into()),
            rows_scanned: Some(500_000),
            bytes_scanned: Some(16_000_000),
            peak_memory_bytes: Some(8_000_000),
            ..Default::default()
        };
        let header = ServerStatistics {
            request_id: Some("qid-1".into()),
            rows_scanned: Some(100),
            bytes_scanned: Some(4_000),
            peak_memory_bytes: None,
            ..Default::default()
        };
        let merged = merge_clickhouse_statistics(Some(&live), header);
        assert_eq!(merged.rows_scanned, Some(500_000));
        assert_eq!(merged.bytes_scanned, Some(16_000_000));
        assert_eq!(merged.peak_memory_bytes, Some(8_000_000));

        // New statement replaces cleanly instead of carrying prior statement's numbers.
        let next_stmt = ServerStatistics {
            request_id: Some("qid-2".into()),
            rows_scanned: Some(42),
            ..Default::default()
        };
        let replaced = merge_clickhouse_statistics(Some(&merged), next_stmt);
        assert_eq!(replaced.request_id.as_deref(), Some("qid-2"));
        assert_eq!(replaced.rows_scanned, Some(42));
        assert_eq!(replaced.peak_memory_bytes, None);
    }
}
