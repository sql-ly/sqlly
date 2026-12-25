//! Grids and detail rows for hits, tables and evidence.

use super::*;

pub(super) fn search_hits_grid(run: &SearchRun, cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    let hits = run.outcome().observed_hits();
    // No Rank column: hits arrive in rank order, so it would only repeat
    // the grid's row numbers. No score column either when no hit has one
    // (a trace's declared hits), rather than a column of NULLs.
    let scored = hits.iter().any(|hit| hit.score.is_some());
    let mut columns = vec![column("lance.detective.record_id_column", "Utf8")];
    if scored {
        // The shared score precision (Search, Search Lab, Detective).
        columns.push(crate::lance::view_support::text_column(
            &score_heading(score_meaning(run)),
            "Utf8",
        ));
    }
    let rows = hits
        .iter()
        .map(|hit| {
            let mut row = vec![CellValue::String(hit.record_id.as_str().to_owned())];
            if scored {
                row.push(hit.score.map_or(CellValue::Null, |score| {
                    CellValue::String(crate::lance::view_support::grid_distance(score))
                }));
            }
            row
        })
        .collect();
    build_result_grid(&ToolQuerySet { columns, rows }, cx)
}

/// The score column's heading: what the score measures and which way is
/// better, e.g. "L2 distance ↓ better".
pub(super) fn score_heading(meaning: ScoreMeaning) -> String {
    let (key, metric) = match meaning {
        ScoreMeaning::Distance(metric) => ("lance.detective.score_distance_column", Some(metric)),
        ScoreMeaning::Bm25 => ("lance.detective.score_bm25_column", None),
        ScoreMeaning::FusedRelevance => ("lance.detective.score_rrf_column", None),
        ScoreMeaning::Directed {
            smaller_is_better: true,
        } => ("lance.detective.score_lower_better_column", None),
        ScoreMeaning::Directed {
            smaller_is_better: false,
        } => ("lance.detective.score_higher_better_column", None),
        ScoreMeaning::Unknown => ("lance.detective.score_column", None),
    };
    match metric {
        Some(metric) => crate::localization::format(
            key,
            &[(
                "metric",
                match metric {
                    VectorMetric::Euclidean => "L2",
                    VectorMetric::Cosine => "Cosine",
                    VectorMetric::DotProduct => "Dot",
                    VectorMetric::Hamming => "Hamming",
                },
            )],
        ),
        None => crate::localization::text(key),
    }
}

pub(super) fn table_grid(table: &TableRows, cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    build_result_grid(
        &ToolQuerySet {
            columns: table.columns.clone(),
            rows: table.rows.clone(),
        },
        cx,
    )
}

pub(super) fn panel(title_key: &'static str, body: AnyElement) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(
            div()
                .px(px(Theme::scaled(8.0)))
                .py(px(Theme::scaled(5.0)))
                .border_b_1()
                .border_color(Theme::border())
                .text_size(px(Theme::font_size_ratio(0.8)))
                .text_color(Theme::text_dim())
                .child(crate::localization::text(title_key)),
        )
        .child(body)
        .into_any_element()
}

/// A flex column that hands its full height to `panel`. Without the flex
/// layout the panel's `flex_1` does nothing, the grid inside it gets zero
/// height and only its header paints (no rows).
pub(super) fn grid_column(panel: AnyElement) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .child(panel)
        .into_any_element()
}

pub(super) fn detail_row(label_key: &'static str, value: String) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(2.0)))
        .pb(px(Theme::scaled(8.0)))
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(0.8)))
                .text_color(Theme::text_dim())
                .child(crate::localization::text(label_key)),
        )
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .child(value),
        )
        .into_any_element()
}

pub(super) fn bounded_json<T: serde::Serialize + ?Sized>(value: &T) -> String {
    const MAX_CHARS: usize = 16_384;
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".into());
    if text.chars().count() <= MAX_CHARS {
        return text;
    }
    let bounded = text.chars().take(MAX_CHARS).collect::<String>();
    format!(
        "{bounded}\n{}",
        crate::localization::format(
            "lance.detective.evidence_truncated",
            &[("max", &MAX_CHARS.to_string())],
        )
    )
}

/// Status as icon plus text, so it reads without color.
pub(super) fn status_badge(status: EvidenceStatus) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(Theme::scaled(3.0)))
        .text_size(px(Theme::font_size_ratio(0.75)))
        .text_color(status_color(status))
        .child(Icon::new(status_icon(status)).xsmall())
        .child(crate::localization::text(status_key(status)))
        .into_any_element()
}
