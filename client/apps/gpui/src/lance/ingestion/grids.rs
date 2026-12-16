//! Result grids for the lab: source columns and records, the strategy
//! comparison and chunk boundaries, plan/run counts, history and metadata
//! search hits.

use super::text::run_status_key;
use super::*;

/// Characters of record or chunk text shown in a grid cell.
const EXCERPT_CHARS: usize = 160;
/// Records listed from a preview snapshot.
const PREVIEW_ROWS: usize = 50;

fn string(text: impl Into<String>) -> CellValue {
    CellValue::String(text.into())
}

fn int(value: u64) -> CellValue {
    CellValue::I64(i64::try_from(value).unwrap_or(i64::MAX))
}

fn yes(flag: bool, key: &'static str) -> CellValue {
    string(if flag {
        crate::localization::text(key)
    } else {
        String::new()
    })
}

pub(super) fn excerpt(text: &str) -> String {
    let mut out: String = text.chars().take(EXCERPT_CHARS).collect();
    if text.chars().count() > EXCERPT_CHARS {
        out.push('…');
    }
    out
}

fn grid(
    columns: Vec<ResultColumn>,
    rows: Vec<Vec<CellValue>>,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    build_result_grid(&ToolQuerySet { columns, rows }, cx)
}

pub(super) fn columns_grid(
    snapshot: &SourceSnapshot,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if snapshot.columns.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.ingestion.column_name_column", "Utf8"),
        column("lance.ingestion.column_mapped_column", "Utf8"),
        column("lance.ingestion.column_secret_column", "Utf8"),
        column("lance.ingestion.column_redacted_column", "Utf8"),
    ];
    let rows = snapshot
        .columns
        .iter()
        .map(|column| {
            vec![
                string(column.name.clone()),
                yes(column.mapped, "lance.ingestion.flag_mapped"),
                yes(column.secret_like, "lance.ingestion.flag_secret_like"),
                yes(column.redacted, "lance.ingestion.flag_redacted"),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}

pub(super) fn records_grid(
    snapshot: &SourceSnapshot,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if snapshot.records.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.ingestion.record_id_column", "Utf8"),
        column("lance.ingestion.record_text_column", "Utf8"),
        column("lance.ingestion.record_timestamp_column", "Utf8"),
        column("lance.ingestion.record_hash_column", "Utf8"),
    ];
    let rows = snapshot
        .records
        .iter()
        .take(PREVIEW_ROWS)
        .map(|record| {
            vec![
                string(record.source_id.clone()),
                string(excerpt(&record.text)),
                record
                    .source_timestamp
                    .clone()
                    .map_or(CellValue::Null, string),
                string(record.content_hash.chars().take(12).collect::<String>()),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}

pub(super) fn comparison_grid(
    previews: &[(StrategyKind, ChunkPreview)],
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if previews.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.ingestion.strategy_column", "Utf8"),
        column("lance.ingestion.chunk_count_column", "Int64"),
        column("lance.ingestion.token_estimate_column", "Int64"),
        column("lance.ingestion.largest_chunk_column", "Int64"),
        column("lance.ingestion.truncation_column", "Int64"),
    ];
    let rows = previews
        .iter()
        .map(|(kind, preview)| {
            vec![
                string(crate::localization::text(kind.key())),
                int(preview.chunks.len() as u64),
                int(preview.total_token_estimate as u64),
                int(preview
                    .chunks
                    .iter()
                    .map(|chunk| chunk.token_estimate)
                    .max()
                    .unwrap_or(0) as u64),
                int(preview.truncation_warnings.len() as u64),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}

pub(super) fn chunks_grid(preview: &ChunkPreview, cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if preview.chunks.is_empty() {
        return None;
    }
    let truncated: std::collections::BTreeSet<usize> = preview
        .truncation_warnings
        .iter()
        .map(|warning| warning.ordinal)
        .collect();
    let columns = vec![
        column("lance.ingestion.ordinal_column", "Int64"),
        column("lance.ingestion.offsets_column", "Utf8"),
        column("lance.ingestion.section_column", "Utf8"),
        column("lance.ingestion.chunk_tokens_column", "Int64"),
        column("lance.ingestion.truncated_column", "Utf8"),
        column("lance.ingestion.chunk_text_column", "Utf8"),
    ];
    let rows = preview
        .chunks
        .iter()
        .map(|chunk| {
            vec![
                int(chunk.ordinal as u64),
                string(format!("{}–{}", chunk.start, chunk.end)),
                chunk.section.clone().map_or(CellValue::Null, string),
                int(chunk.token_estimate as u64),
                yes(
                    truncated.contains(&chunk.ordinal),
                    "lance.ingestion.flag_truncated",
                ),
                string(excerpt(&chunk.text)),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}

pub(super) fn counts_grid(run: &IngestionRun, cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    let counts = &run.counts;
    let columns = vec![
        column("lance.ingestion.count_name_column", "Utf8"),
        column("lance.ingestion.count_value_column", "Int64"),
    ];
    let rows = [
        (
            "lance.ingestion.count_source_records",
            counts.source_records,
        ),
        ("lance.ingestion.count_unchanged", counts.unchanged),
        ("lance.ingestion.count_new", counts.new_records),
        ("lance.ingestion.count_changed", counts.changed_records),
        ("lance.ingestion.count_cleanup", counts.cleanup_only),
        ("lance.ingestion.count_orphaned", counts.orphaned_records),
        ("lance.ingestion.count_rejected", counts.rejected_records),
        (
            "lance.ingestion.count_chunks_written",
            counts.chunks_written,
        ),
        (
            "lance.ingestion.count_chunks_deleted",
            counts.chunks_deleted,
        ),
        (
            "lance.ingestion.count_embedding_calls",
            counts.embedding_calls,
        ),
        ("lance.ingestion.count_retries", counts.embedding_retries),
    ]
    .into_iter()
    .map(|(key, value)| vec![string(crate::localization::text(key)), int(value)])
    .collect();
    grid(columns, rows, cx)
}

pub(super) fn history_grid(
    history: &[IngestionRun],
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if history.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.ingestion.history_run_column", "Utf8"),
        column("lance.ingestion.history_status_column", "Utf8"),
        column("lance.ingestion.history_started_column", "Utf8"),
        column("lance.ingestion.history_table_column", "Utf8"),
        column("lance.ingestion.history_processed_column", "Int64"),
        column("lance.ingestion.history_written_column", "Int64"),
        column("lance.ingestion.history_version_column", "Int64"),
        column("lance.ingestion.history_error_column", "Utf8"),
    ];
    let rows = history
        .iter()
        .map(|run| {
            vec![
                string(run.run_id.chars().take(8).collect::<String>()),
                string(crate::localization::text(run_status_key(run.status))),
                string(run.started_at.to_rfc3339()),
                string(run.target.table.clone()),
                int(run.counts.records_processed),
                int(run.counts.chunks_written),
                run.destination_version.map_or(CellValue::Null, int),
                run.error.clone().map_or(CellValue::Null, string),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}

pub(super) fn metadata_grid(hits: &[MetadataHit], cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if hits.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.ingestion.meta_table_column", "Utf8"),
        column("lance.ingestion.meta_column_column", "Utf8"),
        column("lance.ingestion.meta_score_column", "Float64"),
        column("lance.ingestion.meta_secret_column", "Utf8"),
        column("lance.ingestion.meta_description_column", "Utf8"),
    ];
    let rows = hits
        .iter()
        .map(|hit| {
            let secret = if !hit.secret_like {
                String::new()
            } else if hit.approved {
                crate::localization::text("lance.ingestion.meta_secret_approved")
            } else {
                crate::localization::text("lance.ingestion.meta_secret_withheld")
            };
            vec![
                string(hit.entry.table.clone()),
                hit.entry.column.clone().map_or(CellValue::Null, string),
                CellValue::F64(f64::from(hit.score)),
                string(secret),
                string(hit.entry.description.clone()),
            ]
        })
        .collect();
    let grid = grid(columns, rows, cx)?;
    crate::lance::view_support::score_columns(&grid, &[2], cx);
    Some(grid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpts_are_bounded_and_marked() {
        assert_eq!(excerpt("short"), "short");
        let long = "x".repeat(EXCERPT_CHARS + 5);
        let cut = excerpt(&long);
        assert_eq!(cut.chars().count(), EXCERPT_CHARS + 1);
        assert!(cut.ends_with('…'));
    }
}
