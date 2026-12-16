//! Result grids and the norm histogram for the Observatory.

use super::*;

pub(super) fn paint_histogram(
    bounds: Bounds<Pixels>,
    bins: &[NormHistogramBin],
    window: &mut Window,
    cx: &mut App,
) {
    window.paint_quad(fill(bounds, Theme::panel_bg()));
    let font_size = Theme::scaled_exact(11.0);
    let (frame_x, frame_y) = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
    let max = bins.iter().map(|bin| bin.count).max().unwrap_or(0);
    if bins.is_empty() || max == 0 {
        paint_label(
            window,
            cx,
            &crate::localization::text("lance.observatory.no_norms"),
            (frame_x + Theme::scaled(8.0), frame_y + Theme::scaled(8.0)),
            font_size,
            Theme::text_dim(),
        );
        return;
    }
    // Same bands as the Index Autopsy chart: the max-count label sits in the
    // title band above the bars, the bound labels in the bottom band, all
    // inside the canvas.
    let insets = ChartInsets::for_font(font_size, Theme::scaled_exact(1.0));
    let side = Theme::scaled(8.0);
    let origin_x = frame_x + side;
    let origin_y = frame_y + insets.top;
    let width = f32::from(bounds.size.width) - 2.0 * side;
    let height = f32::from(bounds.size.height) - insets.top - insets.bottom;
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    let bar_width = width / bins.len() as f32;
    for (index, bin) in bins.iter().enumerate() {
        let bar_height = height * bin.count as f32 / max as f32;
        let bar = Bounds::new(
            point(
                px(origin_x + index as f32 * bar_width),
                px(origin_y + height - bar_height),
            ),
            size(px((bar_width - 1.0).max(1.0)), px(bar_height.max(1.0))),
        );
        window.paint_quad(fill(bar, Theme::accent()));
    }
    paint_line(
        window,
        (origin_x, origin_y + height),
        (origin_x + width, origin_y + height),
        Theme::border(),
        1.0,
    );
    if let (Some(first), Some(last)) = (bins.first(), bins.last()) {
        paint_label(
            window,
            cx,
            &crate::lance::view_support::grid_decimal(first.lower, 4),
            (origin_x, origin_y + height + Theme::scaled(2.0)),
            font_size,
            Theme::text_dim(),
        );
        let upper = crate::lance::view_support::grid_decimal(last.upper, 4);
        let upper_width = upper.len() as f32 * font_size * 0.6;
        paint_label(
            window,
            cx,
            &upper,
            (
                origin_x + width - upper_width,
                origin_y + height + Theme::scaled(2.0),
            ),
            font_size,
            Theme::text_dim(),
        );
    }
    paint_label(
        window,
        cx,
        &crate::lance::view_support::grid_count(max),
        (origin_x, frame_y + insets.title_top),
        font_size,
        Theme::text_dim(),
    );
}

pub(super) fn histogram_pane(bins: Vec<NormHistogramBin>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(Theme::scaled(220.0)))
        .h(px(Theme::scaled(190.0)))
        .child(section_label("lance.observatory.histogram_chart_label"))
        .child(
            // The canvas fills what is left under the label; sized to the
            // whole pane it overflowed onto the next heading.
            div().flex_1().min_h_0().child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, cx| paint_histogram(bounds, &bins, window, cx),
                )
                .size_full(),
            ),
        )
        .into_any_element()
}

pub(super) fn percent_text(count: usize, total: usize) -> String {
    if total > 0 {
        format!(
            "{}%",
            crate::lance::view_support::grid_decimal(count as f64 * 100.0 / total as f64, 2)
        )
    } else {
        Default::default()
    }
}

pub(super) fn anomaly_grid(
    rows: &[AnomalyRow],
    scanned: usize,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let columns = vec![
        column("lance.observatory.anomaly_column", "Utf8"),
        column("lance.observatory.count_column", "UInt64"),
        column("lance.observatory.share_column", "Utf8"),
        column("lance.observatory.status_column", "Utf8"),
        // Last, so the fill gives a long ID list the spare width. What
        // each anomaly means sits under the grid (it is the same for every
        // run and was cut short as a column).
        column("lance.observatory.examples_column", "Utf8"),
    ];
    let data = rows
        .iter()
        .map(|row| {
            let status = if row.count == 0 {
                crate::localization::text("lance.observatory.status_none").to_string()
            } else if row.verified_invalid {
                crate::localization::text("lance.observatory.status_verified").to_string()
            } else {
                crate::localization::text("lance.observatory.status_suspected").to_string()
            };
            vec![
                CellValue::String(crate::localization::text(row.kind.key()).to_string()),
                CellValue::I64(row.count as i64),
                CellValue::String(percent_text(row.count, scanned)),
                CellValue::String(status),
                CellValue::String(row.example_ids.join(", ")),
            ]
        })
        .collect();
    build_result_grid(
        &ToolQuerySet {
            columns,
            rows: data,
        },
        cx,
    )
}

pub(super) fn label_grid(rows: &[LabelRow], cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if rows.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.observatory.label_name_column", "Utf8"),
        column("lance.observatory.count_column", "UInt64"),
        column("lance.observatory.share_column", "Utf8"),
    ];
    let data = rows
        .iter()
        .map(|row| {
            vec![
                CellValue::String(if row.label == NULL_LABEL {
                    crate::localization::text("lance.observatory.unlabeled").to_string()
                } else {
                    row.label.clone()
                }),
                CellValue::I64(row.count as i64),
                CellValue::String(format!(
                    "{}%",
                    crate::lance::view_support::grid_decimal(row.share * 100.0, 1)
                )),
            ]
        })
        .collect();
    build_result_grid(
        &ToolQuerySet {
            columns,
            rows: data,
        },
        cx,
    )
}

pub(super) fn histogram_grid(
    bins: &[NormHistogramBin],
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if bins.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.observatory.bin_column", "Utf8"),
        column("lance.observatory.count_column", "UInt64"),
    ];
    let data = bins
        .iter()
        .map(|bin| {
            vec![
                CellValue::String(format!(
                    "{} – {}",
                    crate::lance::view_support::grid_decimal(bin.lower, 4),
                    crate::lance::view_support::grid_decimal(bin.upper, 4)
                )),
                CellValue::I64(bin.count as i64),
            ]
        })
        .collect();
    build_result_grid(
        &ToolQuerySet {
            columns,
            rows: data,
        },
        cx,
    )
}

pub(super) fn stats_grid(stats: &[Option<f64>], cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    let names = [
        "lance.observatory.norm_valid_count",
        "lance.observatory.norm_min",
        "lance.observatory.norm_p10",
        "lance.observatory.norm_p50",
        "lance.observatory.norm_p90",
        "lance.observatory.norm_p95",
        "lance.observatory.norm_max",
        "lance.observatory.norm_mean",
        "lance.observatory.norm_std_dev",
    ];
    let columns = vec![
        column("lance.observatory.statistic_column", "Utf8"),
        column("lance.observatory.value_column", "Utf8"),
    ];
    let data = names
        .iter()
        .zip(stats.iter())
        .enumerate()
        .map(|(index, (name, value))| {
            vec![
                CellValue::String(crate::localization::text(name).to_string()),
                CellValue::String(
                    value
                        .map(|value| stat_value_text(index, value))
                        .unwrap_or_default(),
                ),
            ]
        })
        .collect();
    let grid = build_result_grid(
        &ToolQuerySet {
            columns,
            rows: data,
        },
        cx,
    )?;
    // The values are localized text (a count above norms), so align them
    // the way the grid aligns numbers.
    crate::lance::view_support::right_aligned_text_columns(&grid, &[1], cx);
    Some(grid)
}

/// The first statistic is the valid-vector count: a whole number, not a norm.
fn stat_value_text(index: usize, value: f64) -> String {
    if index == 0 {
        crate::lance::view_support::grid_decimal(value, 0)
    } else {
        crate::lance::view_support::grid_decimal(value, 4)
    }
}

pub(super) fn points_grid(points: &[PcaPoint2d], cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if points.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.observatory.id_column", "Utf8"),
        column("lance.observatory.label_name_column", "Utf8"),
        column("lance.observatory.norm_column", "Float64"),
        column("lance.observatory.x_column", "Float64"),
        column("lance.observatory.y_column", "Float64"),
    ];
    let data = points
        .iter()
        .map(|point| {
            vec![
                CellValue::String(point.id.clone()),
                CellValue::String(point.label.clone().unwrap_or_default()),
                CellValue::F64(point.norm),
                CellValue::F64(point.x),
                CellValue::F64(point.y),
            ]
        })
        .collect();
    let grid = build_result_grid(
        &ToolQuerySet {
            columns,
            rows: data,
        },
        cx,
    )?;
    // Norm and the two projected coordinates at the four decimals the
    // Norm statistics table uses.
    crate::lance::view_support::score_columns(&grid, &[2, 3, 4], cx);
    Some(grid)
}

pub(super) fn drift_grid(
    drift: &VersionDriftSummary,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let columns = vec![
        column("lance.observatory.statistic_column", "Utf8"),
        column("lance.observatory.value_column", "Utf8"),
    ];
    let data: Vec<Vec<CellValue>> = [
        (
            "lance.observatory.drift_matched",
            Some(crate::lance::view_support::grid_count(drift.matched_ids)),
        ),
        (
            "lance.observatory.drift_added",
            Some(crate::lance::view_support::grid_count(drift.added_ids)),
        ),
        (
            "lance.observatory.drift_removed",
            Some(crate::lance::view_support::grid_count(drift.removed_ids)),
        ),
        (
            "lance.observatory.drift_changed",
            Some(crate::lance::view_support::grid_count(
                drift.changed_vectors,
            )),
        ),
        (
            "lance.observatory.drift_mean_cosine",
            drift
                .mean_cosine_similarity
                .map(|value| crate::lance::view_support::grid_decimal(value, 4)),
        ),
        (
            "lance.observatory.drift_min_cosine",
            drift
                .min_cosine_similarity
                .map(|value| crate::lance::view_support::grid_decimal(value, 4)),
        ),
        (
            "lance.observatory.drift_norm_delta",
            drift
                .mean_norm_delta
                .map(|value| crate::lance::view_support::grid_decimal(value, 4)),
        ),
    ]
    .into_iter()
    .map(|(name, value)| {
        vec![
            CellValue::String(crate::localization::text(name).to_string()),
            CellValue::String(value.unwrap_or_default()),
        ]
    })
    .collect();
    build_result_grid(
        &ToolQuerySet {
            columns,
            rows: data,
        },
        cx,
    )
}

#[cfg(test)]
mod tests {
    use super::stat_value_text;

    #[test]
    fn the_valid_vector_count_is_a_whole_number() {
        let english = crate::localization::test_language(sqlly_i18n::Language::English);
        let count = stat_value_text(0, 5120.0);
        let norm = stat_value_text(2, 0.98765);
        assert!(count.starts_with('5') && count.ends_with("120"), "{count}");
        assert!(norm.starts_with('0') && norm.ends_with("9877"), "{norm}");
        drop(english);
        // Grid cells follow the results grid's number format, not the UI
        // language, so German reads the same as English.
        let _german = crate::localization::test_language(sqlly_i18n::Language::German);
        assert_eq!(stat_value_text(0, 5120.0), count);
        assert_eq!(stat_value_text(2, 0.98765), norm);
    }
}
