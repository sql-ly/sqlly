//! List, neighbor and review grids.

use super::*;

pub(super) fn list_grid(cards: &[GalleryCard], cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if cards.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.media.id_column", "Utf8"),
        column("lance.media.label_name_column", "Utf8"),
        column("lance.media.expected_label_column", "Utf8"),
        column("lance.media.status_column", "Utf8"),
        column("lance.media.sha256_column", "Utf8"),
        column("lance.media.kind_column", "Utf8"),
        column("lance.media.width_column", "UInt64"),
        column("lance.media.height_column", "UInt64"),
        column("lance.media.bytes_column", "UInt64"),
        column("lance.media.duplicate_group_column", "Utf8"),
    ];
    let rows = cards
        .iter()
        .map(|card| {
            let dimensions = card
                .descriptor
                .as_ref()
                .and_then(|descriptor| descriptor.dimensions);
            vec![
                CellValue::String(card.id.clone()),
                CellValue::String(
                    card.label
                        .clone()
                        .unwrap_or_else(|| text("lance.media.unlabeled")),
                ),
                CellValue::String(card.expected_label.clone().unwrap_or_default()),
                CellValue::String(text(status_key(&resolved_card_status(card)))),
                CellValue::String(card.sha256.clone().unwrap_or_default()),
                CellValue::String(
                    card.descriptor
                        .as_ref()
                        .map(|descriptor| descriptor.kind.mime().to_owned())
                        .unwrap_or_default(),
                ),
                dimensions.map_or(CellValue::Null, |dimensions| {
                    CellValue::I64(i64::from(dimensions.width))
                }),
                dimensions.map_or(CellValue::Null, |dimensions| {
                    CellValue::I64(i64::from(dimensions.height))
                }),
                card.descriptor
                    .as_ref()
                    .map_or(CellValue::Null, |descriptor| {
                        CellValue::I64(descriptor.byte_length as i64)
                    }),
                CellValue::String(card.duplicate_group.map_or_else(
                    || text("lance.media.unique_item"),
                    |(group, size)| {
                        crate::localization::format(
                            "lance.media.duplicate_group",
                            &[
                                ("group", &group.to_string()),
                                ("size", &crate::lance::view_support::grid_count(size)),
                            ],
                        )
                    },
                )),
            ]
        })
        .collect();
    build_result_grid(&ToolQuerySet { columns, rows }, cx)
}

pub(super) fn neighbor_grid(rows: &[NeighborRow], cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if rows.is_empty() {
        return None;
    }
    // No rank column: the hits arrive nearest first, so the grid's own row
    // numbers already are the rank.
    let columns = vec![
        column("lance.media.id_column", "Utf8"),
        column("lance.media.relation_column", "Utf8"),
        column("lance.media.distance_column", "Float64"),
        column("lance.media.label_name_column", "Utf8"),
        column("lance.media.sha256_column", "Utf8"),
    ];
    let rows = rows
        .iter()
        .map(|row| {
            vec![
                CellValue::String(row.id.clone()),
                CellValue::String(text(neighbor_relation_key(row))),
                CellValue::F64(f64::from(row.distance)),
                CellValue::String(
                    row.label
                        .clone()
                        .unwrap_or_else(|| text("lance.media.unlabeled")),
                ),
                CellValue::String(row.sha256.clone().unwrap_or_default()),
            ]
        })
        .collect();
    distance_grid(columns, rows, "lance.media.distance_column", cx)
}

pub(super) fn review_grid(
    rows: &[ReviewRow],
    status_of: impl Fn(&str) -> Option<MediaItemStatus>,
    same_bytes_as: impl Fn(&ReviewRow) -> Vec<String>,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if rows.is_empty() {
        return None;
    }
    let details: Vec<(String, Option<String>)> = rows
        .iter()
        .map(|row| {
            review_detail(
                &row.reason,
                status_of(&row.id).as_ref(),
                &same_bytes_as(row),
            )
        })
        .collect();
    // The engine's own words only when some row has them, last, so the
    // grid leads with what a person reads.
    let with_original = details.iter().any(|(_, original)| original.is_some());
    // Suggested label only when some row has a suggestion; a column of
    // blanks is noise.
    let with_suggestion = rows.iter().any(|row| {
        row.suggested_label
            .as_deref()
            .is_some_and(|label| !label.is_empty())
    });
    let mut columns = vec![
        column("lance.media.id_column", "Utf8"),
        column("lance.media.reason_column", "Utf8"),
        column("lance.media.detail_column", "Utf8"),
    ];
    if with_suggestion {
        columns.push(column("lance.media.suggested_label_column", "Utf8"));
    }
    if with_original {
        columns.push(column("lance.media.original_message_column", "Utf8"));
    }
    let rows = rows
        .iter()
        .zip(details)
        .map(|(row, (detail, original))| {
            let mut cells = vec![
                CellValue::String(row.id.clone()),
                CellValue::String(text(review_reason_key(&row.reason))),
                CellValue::String(detail),
            ];
            if with_suggestion {
                cells.push(CellValue::String(
                    row.suggested_label.clone().unwrap_or_default(),
                ));
            }
            if with_original {
                cells.push(CellValue::String(original.unwrap_or_default()));
            }
            cells
        })
        .collect();
    build_result_grid(&ToolQuerySet { columns, rows }, cx)
}

/// A grid whose distance column (titled by `distance_key`) shows the same
/// four decimals as every other Lance distance.
pub(super) fn distance_grid(
    columns: Vec<sqlly_core::ResultColumn>,
    mut rows: Vec<Vec<CellValue>>,
    distance_key: &str,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let title = text(distance_key);
    let distance = columns.iter().position(|column| column.name == title);
    if let Some(distance) = distance {
        // The anchor's distance to itself can come back as -0.0, which would
        // print as "-0.0000".
        for row in &mut rows {
            if let Some(CellValue::F64(value)) = row.get_mut(distance)
                && *value == 0.0
            {
                *value = 0.0;
            }
        }
    }
    let grid = build_result_grid(&ToolQuerySet { columns, rows }, cx)?;
    if let Some(distance) = distance {
        crate::lance::view_support::score_columns(&grid, &[distance], cx);
    }
    Some(grid)
}
