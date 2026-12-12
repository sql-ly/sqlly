//! Extent X-ray wording: every label, evidence line and compare cell,
//! looked up in the catalog from the model's typed values.

use super::*;

/// A Compare menu item: when it was saved, and what it covered, so several
/// snapshots of one table can be told apart.
pub(super) fn snapshot_menu_label(s: &Snapshot) -> String {
    let when = format_ms(s.saved_at_ms);
    match (s.total_extents, s.sampled_extents) {
        (Some(extents), Some(sampled)) => localization::format(
            "extent_xray.toolbar.compare_menu_item_sampled",
            &[
                ("saved_at", when),
                ("extents", group_digits(extents)),
                ("sampled", group_digits(sampled as u64)),
            ],
        ),
        (Some(extents), None) => localization::format(
            "extent_xray.toolbar.compare_menu_item",
            &[("saved_at", when), ("extents", group_digits(extents))],
        ),
        (None, _) => when,
    }
}

pub(super) fn coverage_note(coverage: Coverage) -> Option<String> {
    match coverage {
        Coverage::Complete => None,
        // The list was cut at the cap, so it is the newest extents.
        Coverage::Partial { shown, total } if shown >= EXTENT_CAP => Some(localization::format(
            "extent_xray.extents.partial_note",
            &[
                ("shown", group_digits(shown as u64)),
                ("total", group_digits(total)),
            ],
        )),
        // Under the cap: the two commands simply disagree (they are read at
        // different times), so "newest" would be wrong.
        Coverage::Partial { shown, total } => Some(localization::format(
            "extent_xray.extents.count_mismatch_note",
            &[
                ("shown", group_digits(shown as u64)),
                ("total", group_digits(total)),
            ],
        )),
        Coverage::CappedUnknownTotal { shown } => Some(localization::format(
            "extent_xray.extents.capped_note",
            &[("shown", group_digits(shown as u64))],
        )),
    }
}

pub(super) fn bar_label(bar: BarSelection) -> String {
    match bar {
        BarSelection::Size(bucket) => match model::size_bucket_bounds(bucket) {
            (None, Some(high)) => localization::format(
                "extent_xray.chart.size_under_label",
                &[("high", short_bytes(high))],
            ),
            (Some(low), None) => localization::format(
                "extent_xray.chart.size_over_label",
                &[("low", short_bytes(low))],
            ),
            (low, high) => localization::format(
                "extent_xray.chart.size_range_label",
                &[
                    ("low", short_bytes(low.unwrap_or(0))),
                    ("high", short_bytes(high.unwrap_or(0))),
                ],
            ),
        },
        BarSelection::Age(band) => match band {
            AgeBand::LastHour => localization::text("extent_xray.chart.age_last_hour"),
            AgeBand::LastDay => localization::text("extent_xray.chart.age_last_day"),
            AgeBand::LastWeek => localization::text("extent_xray.chart.age_last_week"),
            AgeBand::LastMonth => localization::text("extent_xray.chart.age_last_month"),
            AgeBand::LastQuarter => localization::text("extent_xray.chart.age_last_quarter"),
            AgeBand::LastYear => localization::text("extent_xray.chart.age_last_year"),
            AgeBand::Older => localization::text("extent_xray.chart.age_older"),
        },
    }
}

pub(super) fn severity_glyph(severity: Severity) -> (IconName, Hsla, String) {
    match severity {
        Severity::Ok => (
            IconName::CircleCheck,
            Theme::success(),
            localization::text("extent_xray.rules.severity_ok"),
        ),
        Severity::Warning => (
            IconName::TriangleAlert,
            Theme::warning(),
            localization::text("extent_xray.rules.severity_warning"),
        ),
        Severity::NotEnoughData => (
            IconName::Minus,
            Theme::text_dim(),
            localization::text("extent_xray.rules.severity_not_enough_data"),
        ),
        Severity::NotReported => (
            IconName::Minus,
            Theme::text_dim(),
            localization::text("extent_xray.rules.severity_not_reported"),
        ),
        Severity::PartialList => (
            IconName::Minus,
            Theme::text_dim(),
            localization::text("extent_xray.rules.severity_partial_list"),
        ),
    }
}

pub(super) fn rule_name(rule: RuleId) -> String {
    match rule {
        RuleId::SmallExtents => localization::text("extent_xray.rules.small_extents_name"),
        RuleId::CreationBurst => localization::text("extent_xray.rules.creation_burst_name"),
        RuleId::SizeSkew => localization::text("extent_xray.rules.size_skew_name"),
        RuleId::CompressionOutliers => localization::text("extent_xray.rules.compression_name"),
        RuleId::BeyondRetention => localization::text("extent_xray.rules.retention_name"),
    }
}

pub(super) fn rule_cause(rule: RuleId) -> String {
    match rule {
        RuleId::SmallExtents => localization::text("extent_xray.rules.small_extents_cause"),
        RuleId::CreationBurst => localization::text("extent_xray.rules.creation_burst_cause"),
        RuleId::SizeSkew => localization::text("extent_xray.rules.size_skew_cause"),
        RuleId::CompressionOutliers => localization::text("extent_xray.rules.compression_cause"),
        RuleId::BeyondRetention => localization::text("extent_xray.rules.retention_cause"),
    }
}

pub(super) fn threshold_label(field: ThresholdField) -> String {
    match field {
        ThresholdField::SmallExtentMb => {
            localization::text("extent_xray.thresholds.small_extent_mb_label")
        }
        ThresholdField::SmallSharePct => {
            localization::text("extent_xray.thresholds.small_share_pct_label")
        }
        ThresholdField::BurstWindowMinutes => {
            localization::text("extent_xray.thresholds.burst_window_minutes_label")
        }
        ThresholdField::BurstExtents => {
            localization::text("extent_xray.thresholds.burst_extents_label")
        }
        ThresholdField::SkewRatio => localization::text("extent_xray.thresholds.skew_ratio_label"),
        ThresholdField::CompressionFactor => {
            localization::text("extent_xray.thresholds.compression_factor_label")
        }
        ThresholdField::RetentionGraceDays => {
            localization::text("extent_xray.thresholds.retention_grace_days_label")
        }
    }
}

pub(super) fn evidence_text(evidence: &Evidence, t: &Thresholds) -> String {
    match evidence {
        Evidence::SmallExtents {
            small,
            judged,
            share_pct,
        } => localization::format(
            "extent_xray.rules.small_extents_evidence",
            &[
                ("small", group_digits(*small as u64)),
                ("judged", group_digits(*judged as u64)),
                ("share", format_pct(*share_pct)),
                (
                    "size",
                    short_bytes((t.small_extent_mb * 1_000_000.0) as u64),
                ),
            ],
        ),
        Evidence::CreationBurst { extents, start } => localization::format(
            "extent_xray.rules.creation_burst_evidence",
            &[
                ("count", group_digits(*extents as u64)),
                ("minutes", trim_number(t.burst_window_minutes)),
                ("start", start.map(format_dt).unwrap_or_default()),
            ],
        ),
        Evidence::SizeSkew { p50, p95, ratio } => localization::format(
            "extent_xray.rules.size_skew_evidence",
            &[
                ("p95", short_bytes(*p95)),
                ("p50", short_bytes(*p50)),
                ("ratio", format_ratio(*ratio)),
            ],
        ),
        Evidence::Compression {
            outliers,
            judged,
            median_ratio,
        } => localization::format(
            "extent_xray.rules.compression_evidence",
            &[
                ("outliers", group_digits(*outliers as u64)),
                ("judged", group_digits(*judged as u64)),
                ("factor", trim_number(t.compression_factor)),
                ("median", format_ratio(*median_ratio)),
            ],
        ),
        Evidence::Retention {
            beyond,
            retention_days,
            oldest,
        } => localization::format(
            "extent_xray.rules.retention_evidence",
            &[
                ("count", group_digits(*beyond as u64)),
                ("days", trim_number(*retention_days)),
                ("grace", trim_number(t.retention_grace_days)),
                ("oldest", oldest.map(format_dt).unwrap_or_default()),
            ],
        ),
        Evidence::RetentionOldest {
            retention_days,
            oldest,
        } => localization::format(
            "extent_xray.rules.retention_oldest_evidence",
            &[
                ("oldest", format_dt(*oldest)),
                ("days", trim_number(*retention_days)),
                ("grace", trim_number(t.retention_grace_days)),
            ],
        ),
        Evidence::RetentionPartial { shown } => localization::format(
            "extent_xray.rules.retention_partial_evidence",
            &[("shown", group_digits(*shown as u64))],
        ),
        Evidence::NotEnough { have, need } => localization::format(
            "extent_xray.rules.not_enough_evidence",
            &[
                ("have", group_digits(*have as u64)),
                ("need", group_digits(*need as u64)),
            ],
        ),
        Evidence::RetentionNotReported => {
            localization::text("extent_xray.rules.retention_not_reported_evidence")
        }
    }
}

pub(super) fn metric_label(metric: Metric) -> String {
    match metric {
        Metric::TotalExtents => localization::text("extent_xray.compare.total_extents_metric"),
        Metric::TotalRows => localization::text("extent_xray.compare.total_rows_metric"),
        Metric::OriginalSize => localization::text("extent_xray.compare.original_size_metric"),
        Metric::CompressedSize => localization::text("extent_xray.compare.compressed_size_metric"),
        Metric::CompressionRatio => {
            localization::text("extent_xray.compare.compression_ratio_metric")
        }
        Metric::HotSize => localization::text("extent_xray.compare.hot_size_metric"),
        Metric::SampledExtents => localization::text("extent_xray.compare.sampled_extents_metric"),
        Metric::SmallThreshold => localization::text("extent_xray.compare.small_threshold_metric"),
        Metric::SmallShare => localization::text("extent_xray.compare.small_share_metric"),
        Metric::P50Size => localization::text("extent_xray.compare.p50_size_metric"),
        Metric::P95Size => localization::text("extent_xray.compare.p95_size_metric"),
    }
}

pub(super) fn metric_value(metric: Metric, value: Option<f64>) -> String {
    let Some(v) = value else {
        return localization::text("extent_xray.compare.not_reported_value");
    };
    match metric.unit() {
        MetricUnit::Count => group_digits(v.max(0.0) as u64),
        MetricUnit::Bytes => short_bytes(v.max(0.0) as u64),
        MetricUnit::Ratio => format_ratio(v),
        MetricUnit::Percent => format_pct(v),
    }
}

/// The connection name and cluster host the header shows. Debug demo data
/// (`demo_cluster`) never borrows the active connection's name or host: the
/// fixture did not come from that cluster.
pub(super) fn header_identity<'a>(
    name: Option<&'a str>,
    host: Option<String>,
    demo_cluster: Option<&str>,
) -> (Option<&'a str>, Option<String>) {
    match demo_cluster {
        Some(cluster) => (None, Some(cluster.to_string())),
        None => (name, host),
    }
}

/// See [`ExtentXrayView::target_label`]. A connection named after its host
/// is not repeated.
pub(super) fn target_label(
    name: Option<&str>,
    cluster: Option<&str>,
    database: &str,
    table: &str,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let name = name.map(str::trim).filter(|n| !n.is_empty());
    if let Some(name) = name {
        parts.push(name.to_string());
    }
    if let Some(cluster) = cluster.map(str::trim).filter(|c| !c.is_empty())
        && name.is_none_or(|n| !n.eq_ignore_ascii_case(cluster))
    {
        parts.push(cluster.to_string());
    }
    parts.push(if database.is_empty() {
        table.to_string()
    } else {
        format!("{database}.{table}")
    });
    parts.join(" · ")
}

/// The Change cell of the compare table, and whether it is the muted
/// "nothing to see" kind (not reported, or no change).
pub(super) fn metric_change(d: &MetricDelta) -> (String, bool) {
    let Some(change) = d.change() else {
        return ("—".to_string(), true);
    };
    // Equal as shown means no change: a column of "0", "0 B" and "0×"
    // read like data, and a real change did not stand out.
    if metric_value(d.metric, d.before) == metric_value(d.metric, d.after) {
        return (
            localization::text("extent_xray.compare.no_change_value"),
            true,
        );
    }
    let sign = if change > 0.0 { "+" } else { "−" };
    let magnitude = match d.metric.unit() {
        // A ratio moves by a plain amount ("+0.1"), not "0.1×", taken
        // between the figures as shown (7.24× → 7.26× reads 7.2× → 7.3×).
        MetricUnit::Ratio => {
            let shown = |v: Option<f64>| (v.unwrap_or_default() * 10.0).round() / 10.0;
            trim_number((shown(d.after) - shown(d.before)).abs())
        }
        _ => metric_value(d.metric, Some(change.abs())),
    };
    (format!("{sign}{magnitude}"), false)
}
