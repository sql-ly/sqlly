//! Grids for rows, schema, indexes, versions and search hits.

use super::*;

pub(super) use crate::lance::view_support::metadata_grid;

pub(super) fn schema_grid(
    schema: &SchemaViewModel,
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    // Field metadata is usually absent; an all-blank column is noise.
    let show_metadata = schema_shows_metadata(schema);
    // No depth column: a nested field's name is its whole dotted path
    // ("meta.tags"), which already shows where it sits.
    let mut columns = vec![
        ResultColumn {
            name: crate::localization::text("lance.schema.name_column"),
            data_type: "Utf8".into(),
            nullable: false,
        },
        ResultColumn {
            name: crate::localization::text("lance.schema.type_column"),
            data_type: "Utf8".into(),
            nullable: false,
        },
        ResultColumn {
            name: crate::localization::text("lance.schema.nullable_column"),
            data_type: "Boolean".into(),
            nullable: false,
        },
    ];
    if show_metadata {
        columns.push(ResultColumn {
            name: crate::localization::text("lance.schema.metadata_column"),
            data_type: "Utf8".into(),
            nullable: true,
        });
    }
    columns.push(ResultColumn {
        name: crate::localization::text("lance.schema.role_column"),
        data_type: "Utf8".into(),
        nullable: false,
    });
    let rows = schema
        .fields
        .iter()
        .map(|field| {
            let role = schema_role_cell(field);
            let mut row = vec![
                CellValue::String(field.path.clone()),
                CellValue::String(crate::lance::view_support::arrow_type_label(
                    &field.full_type,
                )),
                CellValue::Bool(field.nullable),
            ];
            if show_metadata {
                // No field metadata is the normal case: blank, not NULL.
                row.push(CellValue::String(field.metadata.clone()));
            }
            row.push(CellValue::String(role));
            row
        })
        .collect();
    metadata_grid(columns, rows, cx)
}

/// Whether any field carries metadata worth a column.
pub(super) fn schema_shows_metadata(schema: &SchemaViewModel) -> bool {
    schema
        .fields
        .iter()
        .any(|field| !field.metadata.trim().is_empty())
}

/// The Indexes grid in plain words: what each index is for and on which
/// columns ("Full-text index on text"), then its name, type, coverage, size
/// and age. Columns the engine left empty for every index are omitted, and
/// the engine's own identifiers (UUID, type URL, field ids, versions) sit
/// together in a trailing Engine details column.
pub(super) fn indexes_grid(
    indexes: &IndexList,
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    let list = &indexes.indices;
    let date_format = crate::preferences::ResultFormattingPreferences::load()
        .defaults
        .date_format;
    let mut columns = Vec::new();
    let mut cells: Vec<Vec<CellValue>> = vec![Vec::new(); list.len()];
    let mut add = |header: String, data_type: &str, values: Vec<CellValue>| {
        if values.iter().all(|value| *value == CellValue::Null) {
            return;
        }
        columns.push(ResultColumn {
            name: header,
            data_type: data_type.to_string(),
            nullable: true,
        });
        for (row, value) in cells.iter_mut().zip(values) {
            row.push(value);
        }
    };
    add(
        crate::localization::text("lance.indexes.index_column"),
        "Utf8",
        list.iter()
            .map(|index| CellValue::String(index_summary(index)))
            .collect(),
    );
    add(
        crate::localization::text("lance.indexes.name_column"),
        "Utf8",
        list.iter()
            .map(|index| CellValue::String(index.name.clone()))
            .collect(),
    );
    add(
        crate::localization::text("lance.indexes.type_column"),
        "Utf8",
        list.iter()
            .map(|index| CellValue::String(index.index_type.clone()))
            .collect(),
    );
    add(
        crate::localization::text("lance.indexes.indexed_rows_column"),
        "UInt64",
        list.iter()
            .map(|index| optional_u64(index.indexed_rows))
            .collect(),
    );
    add(
        crate::localization::text("lance.indexes.unindexed_rows_column"),
        "UInt64",
        list.iter()
            .map(|index| optional_u64(index.unindexed_rows))
            .collect(),
    );
    add(
        crate::localization::text("lance.indexes.size_column"),
        "UInt64",
        list.iter()
            .map(|index| optional_u64(index.size_bytes))
            .collect(),
    );
    add(
        crate::localization::text("lance.indexes.segments_column"),
        "UInt64",
        list.iter()
            .map(|index| {
                index
                    .segment_count
                    .map(|value| CellValue::I64(value.into()))
                    .unwrap_or(CellValue::Null)
            })
            .collect(),
    );
    add(
        crate::localization::text("lance.indexes.created_column"),
        "Timestamp",
        list.iter()
            .map(|index| {
                optional(
                    index
                        .created_at
                        .as_ref()
                        .map(|at| date_time_text(at, &date_format)),
                )
            })
            .collect(),
    );
    add(
        crate::localization::text("lance.indexes.engine_details_column"),
        "Utf8",
        list.iter()
            .map(|index| optional(engine_details(index)))
            .collect(),
    );
    let rows = cells;
    metadata_grid(columns, rows, cx)
}

/// What an index is for, on which columns: "Full-text index on text".
pub(super) fn index_summary(index: &sqlly_lance::IndexMetadata) -> String {
    let kind = index_kind_key(&index.index_type, index.type_url.as_deref());
    crate::localization::format(kind, &[("columns", &index.columns.join(", "))])
}

fn index_kind_key(index_type: &str, type_url: Option<&str>) -> &'static str {
    let index_type = index_type.to_ascii_uppercase();
    let type_url = type_url.unwrap_or_default();
    if matches!(index_type.as_str(), "FTS" | "INVERTED")
        || type_url.ends_with("InvertedIndexDetails")
    {
        "lance.indexes.kind_full_text"
    } else if index_type.starts_with("IVF")
        || index_type.starts_with("HNSW")
        || index_type.contains("VECTOR")
        || type_url.ends_with("VectorIndexDetails")
    {
        "lance.indexes.kind_vector"
    } else if matches!(
        index_type.as_str(),
        "BTREE" | "BITMAP" | "LABEL_LIST" | "NGRAM" | "ZONEMAP" | "BLOOMFILTER" | "SCALAR"
    ) {
        "lance.indexes.kind_scalar"
    } else {
        "lance.indexes.kind_other"
    }
}

/// The engine's own identifiers for an index, `key: value` pairs joined by
/// "; ", leaving out what the engine did not report.
pub(super) fn engine_details(index: &sqlly_lance::IndexMetadata) -> Option<String> {
    fn list<T: serde::Serialize>(value: &Option<Vec<T>>) -> Option<String> {
        value
            .as_ref()
            .and_then(|value| serde_json::to_string(value).ok())
    }
    let fields = [
        ("id", index.id.clone()),
        ("type_url", index.type_url.clone()),
        ("field_ids", list(&index.field_ids)),
        ("dataset_versions", list(&index.dataset_versions)),
        ("index_versions", list(&index.index_versions)),
        (
            "details",
            index.details.as_ref().map(|value| value.to_string()),
        ),
    ];
    let parts: Vec<String> = fields
        .into_iter()
        .filter_map(|(name, value)| value.map(|value| format!("{name}: {value}")))
        .collect();
    (!parts.is_empty()).then(|| parts.join("; "))
}

pub(super) fn versions_grid(
    versions: &VersionList,
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    let columns = versions_columns();
    let date_format = crate::preferences::ResultFormattingPreferences::load()
        .defaults
        .date_format;
    let rows = versions
        .versions
        .iter()
        .map(|version| {
            vec![
                unsigned_u64(version.version),
                CellValue::String(date_time_text(&version.timestamp, &date_format)),
                optional_u64(version.manifest_size),
                json_value(&version.metadata),
            ]
        })
        .collect();
    metadata_grid(columns, rows, cx)
}

pub(super) fn versions_columns() -> Vec<ResultColumn> {
    vec![
        text_column(
            &crate::localization::text("lance.versions.version_column"),
            "UInt64",
        ),
        text_column(
            &crate::localization::text("lance.versions.timestamp_column"),
            "Timestamp",
        ),
        text_column(
            &crate::localization::text("lance.versions.manifest_size_column"),
            "UInt64",
        ),
        text_column(
            &crate::localization::text("lance.versions.metadata_column"),
            "Utf8",
        ),
    ]
}

/// The Role cell: the vector evidence for a candidate, "role unknown" only
/// for list columns that could hold vectors, and blank for scalar columns,
/// which plainly are not vectors.
pub(super) fn schema_role_cell(field: &super::super::view_model::SchemaFieldRow) -> String {
    let maybe_vector = field.full_type.starts_with("FixedSizeList<")
        || field.full_type.starts_with("List<")
        || field.full_type.starts_with("LargeList<");
    match &field.vector {
        VectorEvidence::Candidate { .. } => schema_role_text(&field.vector),
        VectorEvidence::Unknown if maybe_vector => schema_role_text(&field.vector),
        VectorEvidence::Unknown => String::new(),
    }
}

/// A version or index time in the app's Date format with its zone named,
/// as the Overview shows instants ("2026-12-10 18:40:38 UTC"), instead of
/// RFC 3339 with microseconds.
pub(super) fn date_time_text(
    at: &chrono::DateTime<chrono::Utc>,
    format: &crate::preferences::DateFormat,
) -> String {
    super::overview::instant_text(*at, format)
}

pub(super) fn optional(value: Option<String>) -> CellValue {
    value.map(CellValue::String).unwrap_or(CellValue::Null)
}

pub(super) fn optional_u64(value: Option<u64>) -> CellValue {
    value.map(unsigned_u64).unwrap_or(CellValue::Null)
}

pub(super) fn unsigned_u64(value: u64) -> CellValue {
    i64::try_from(value)
        .map(CellValue::I64)
        .unwrap_or_else(|_| CellValue::String(value.to_string()))
}

pub(super) fn json_value<T: serde::Serialize + ?Sized>(value: &T) -> CellValue {
    serde_json::to_string(value)
        .map(CellValue::String)
        .unwrap_or(CellValue::Null)
}

pub(super) fn prepend_rank(table: &mut TableRows) {
    table.columns.insert(
        0,
        ResultColumn {
            name: "_rank".into(),
            data_type: "UInt64".into(),
            nullable: false,
        },
    );
    for (index, row) in table.rows.iter_mut().enumerate() {
        row.insert(0, CellValue::I64((index + 1) as i64));
    }
}

#[cfg(test)]
mod schema_column_tests {
    use super::*;
    use crate::lance::view_model::SchemaFieldRow;

    fn row(metadata: &str) -> SchemaFieldRow {
        SchemaFieldRow {
            path: "id".into(),
            name: "id".into(),
            depth: 0,
            full_type: "Utf8".into(),
            nullable: false,
            metadata: metadata.into(),
            vector: VectorEvidence::Unknown,
        }
    }

    fn schema(rows: Vec<SchemaFieldRow>) -> SchemaViewModel {
        SchemaViewModel {
            resolved_version: 1,
            fields: rows,
            search_vectors: Vec::new(),
            vector_descriptors: Vec::new(),
        }
    }

    #[test]
    fn an_all_blank_metadata_column_is_left_out() {
        assert!(!schema_shows_metadata(&schema(vec![row(""), row("  ")])));
        assert!(schema_shows_metadata(&schema(vec![
            row(""),
            row("{\"unit\":\"cm\"}")
        ])));
        assert!(!schema_shows_metadata(&schema(Vec::new())));
    }
}

#[cfg(test)]
mod index_grid_tests {
    use super::*;

    fn index(index_type: &str, type_url: Option<&str>, column: &str) -> sqlly_lance::IndexMetadata {
        sqlly_lance::IndexMetadata {
            id: Some("5a228d0a".into()),
            name: format!("{column}_idx"),
            index_type: index_type.into(),
            type_url: type_url.map(str::to_owned),
            columns: vec![column.into()],
            field_ids: None,
            dataset_versions: None,
            index_versions: Some(vec![2]),
            created_at: None,
            indexed_rows: None,
            unindexed_rows: None,
            size_bytes: None,
            segment_count: None,
            details: None,
        }
    }

    #[test]
    fn an_index_reads_as_what_it_is_for_and_its_columns() {
        let fts = index("FTS", Some("/lance.table.InvertedIndexDetails"), "text");
        assert_eq!(
            index_summary(&fts),
            crate::localization::format("lance.indexes.kind_full_text", &[("columns", "text")])
        );
        assert_eq!(index_summary(&fts), "Full-text index on text");
        let vector = index("IVF_PQ", None, "vector");
        assert_eq!(
            index_summary(&vector),
            crate::localization::format("lance.indexes.kind_vector", &[("columns", "vector")])
        );
        let scalar = index("BTREE", None, "id");
        assert_eq!(
            index_summary(&scalar),
            crate::localization::format("lance.indexes.kind_scalar", &[("columns", "id")])
        );
        let other = index("SOMETHING_NEW", None, "x");
        assert_eq!(
            index_summary(&other),
            crate::localization::format("lance.indexes.kind_other", &[("columns", "x")])
        );
    }

    #[test]
    fn engine_identifiers_are_kept_together_without_nulls() {
        let fts = index("FTS", Some("/lance.table.InvertedIndexDetails"), "text");
        assert_eq!(
            engine_details(&fts).as_deref(),
            Some("id: 5a228d0a; type_url: /lance.table.InvertedIndexDetails; index_versions: [2]")
        );
    }

    #[test]
    fn versions_grid_headers_use_catalog_entries() {
        let names: Vec<String> = versions_columns().into_iter().map(|col| col.name).collect();
        assert_eq!(
            names,
            vec![
                crate::localization::text("lance.versions.version_column"),
                crate::localization::text("lance.versions.timestamp_column"),
                crate::localization::text("lance.versions.manifest_size_column"),
                crate::localization::text("lance.versions.metadata_column"),
            ]
        );
    }
}
