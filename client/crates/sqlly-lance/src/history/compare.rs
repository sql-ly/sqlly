use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use arrow::row::{RowConverter, Rows, SortField};
use arrow::util::display::{ArrayFormatter, FormatOptions};
use arrow_array::{Array, RecordBatch};
use arrow_schema::{FieldRef, Schema};
use datafusion::sql::sqlparser::dialect::GenericDialect;
use datafusion::sql::sqlparser::parser::Parser;
use datafusion::sql::sqlparser::tokenizer::{Token, Tokenizer, Whitespace};
use futures::StreamExt;

use super::value::{canonical_type_tag, sort_options};
use super::{
    HistoryChange, HistoryCompareRequest, HistoryComparison, HistoryComparisonStatus,
    HistoryDiffCounts, HistoryError, HistoryFieldChange, HistoryKey, HistoryMetadataDiff,
    HistoryRecord, HistoryRecordDiff, HistoryResult, HistorySchemaDiff, HistorySchemaField,
    HistorySchemaFieldDiff, HistoryValue, MAX_HISTORY_DIFF_LIMIT,
};
use crate::{
    BatchStream, CancellationToken, LanceAdapter, MAX_SQL_BYTES, SchemaMetadata, SqlRequest,
    SqlTable,
};

/// Compares two retained versions through key-sorted, version-pinned read streams.
///
/// At most `row_budget` records from each filtered version participate, with one additional row
/// used to detect truncation. `Full` requests whole-scope coverage but still returns `Partial`
/// when that explicit budget is exceeded; `Bounded` can also prove `Complete` for smaller inputs.
/// Counts are exact for the compared key prefix, never for unexamined rows. `diff_limit` bounds
/// materialized output without stopping the merge or changing counts. Stored added, removed and
/// changed records carry the full row of each side they exist on. Schema diffs always cover
/// the complete schemas. Neither scan changes head or requires a writable adapter.
pub async fn compare_versions(
    adapter: &LanceAdapter,
    request: HistoryCompareRequest,
    cancellation: CancellationToken,
) -> HistoryResult<HistoryComparison> {
    validate_request(&request)?;
    let before = adapter
        .schema(&request.table, Some(request.before_version), &cancellation)
        .await?;
    let after = adapter
        .schema(&request.table, Some(request.after_version), &cancellation)
        .await?;
    ensure_exact_version(&before, request.before_version)?;
    ensure_exact_version(&after, request.after_version)?;
    let schema = compare_schemas(&before.arrow_schema, &after.arrow_schema);
    let key_indices = validate_keys(&request, &before, &after)?;
    let aligned = align_columns(&before.arrow_schema, &after.arrow_schema);

    let before_stream = sorted_version_stream(
        adapter,
        &request,
        request.before_version,
        &key_indices,
        &cancellation,
    )
    .await?;
    let after_stream = sorted_version_stream(
        adapter,
        &request,
        request.after_version,
        &key_indices,
        &cancellation,
    )
    .await?;
    let before_source = BatchSource::new(before_stream, &before.arrow_schema)?;
    let after_source = BatchSource::new(after_stream, &after.arrow_schema)?;
    let before_state = CursorState::new(
        request.before_version,
        request.key_columns.clone(),
        &before.arrow_schema,
        request.options.row_budget,
    )?;
    let after_state = CursorState::new(
        request.after_version,
        request.key_columns.clone(),
        &after.arrow_schema,
        request.options.row_budget,
    )?;
    let merged = merge(
        before_source,
        before_state,
        after_source,
        after_state,
        &aligned,
        request.options.diff_limit,
        request.options.include_unchanged,
    )
    .await?;

    Ok(HistoryComparison {
        table: request.table,
        before_version: request.before_version,
        after_version: request.after_version,
        key_columns: request.key_columns,
        mode: request.options.mode,
        row_budget: request.options.row_budget,
        filter: request.options.filter,
        status: if merged.before_budget_exceeded || merged.after_budget_exceeded {
            HistoryComparisonStatus::Partial
        } else {
            HistoryComparisonStatus::Complete
        },
        before_budget_exceeded: merged.before_budget_exceeded,
        after_budget_exceeded: merged.after_budget_exceeded,
        before_rows: merged.before_rows,
        after_rows: merged.after_rows,
        counts: merged.counts,
        schema,
        records: merged.records,
        records_truncated: merged.records_truncated,
    })
}

pub fn compare_schemas(before: &Schema, after: &Schema) -> HistorySchemaDiff {
    let mut before_fields = BTreeMap::new();
    let mut after_fields = BTreeMap::new();
    for field in before.fields() {
        flatten_field(field, field.name(), &mut before_fields);
    }
    for field in after.fields() {
        flatten_field(field, field.name(), &mut after_fields);
    }
    let paths = before_fields
        .keys()
        .chain(after_fields.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    let fields = paths
        .into_iter()
        .map(|path| {
            let before = before_fields.get(&path).cloned();
            let after = after_fields.get(&path).cloned();
            let change = match (&before, &after) {
                (None, Some(_)) => HistoryChange::Added,
                (Some(_), None) => HistoryChange::Removed,
                (Some(before), Some(after)) if before == after => HistoryChange::Unchanged,
                (Some(_), Some(_)) => HistoryChange::Changed,
                (None, None) => unreachable!("path came from at least one schema"),
            };
            HistorySchemaFieldDiff {
                path,
                change,
                before,
                after,
            }
        })
        .collect();
    let before_metadata = before
        .metadata()
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<BTreeMap<_, _>>();
    let after_metadata = after
        .metadata()
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<BTreeMap<_, _>>();
    let metadata_keys = before_metadata
        .keys()
        .chain(after_metadata.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    let metadata = metadata_keys
        .into_iter()
        .filter_map(|key| {
            let before = before_metadata.get(&key).cloned();
            let after = after_metadata.get(&key).cloned();
            (before != after).then_some(HistoryMetadataDiff { key, before, after })
        })
        .collect();
    HistorySchemaDiff { fields, metadata }
}

fn flatten_field(field: &FieldRef, path: &str, output: &mut BTreeMap<String, HistorySchemaField>) {
    output.insert(
        path.to_owned(),
        HistorySchemaField {
            data_type: field.data_type().clone(),
            nullable: field.is_nullable(),
            metadata: field
                .metadata()
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        },
    );
    if let crate::DataType::Struct(children) = field.data_type() {
        for child in children {
            flatten_field(child, &format!("{path}.{}", child.name()), output);
        }
    }
}

fn validate_request(request: &HistoryCompareRequest) -> HistoryResult<()> {
    if request.table.is_empty()
        || request.table == "."
        || request.table == ".."
        || request.table.contains(['/', '\\', '\0'])
    {
        return Err(HistoryError::invalid(
            "table",
            "invalid local table identifier",
        ));
    }
    if request.before_version == 0 || request.after_version == 0 {
        return Err(HistoryError::invalid(
            "version",
            "dataset versions start at 1",
        ));
    }
    if request.key_columns.is_empty() || request.key_columns.len() > 64 {
        return Err(HistoryError::invalid(
            "key_columns",
            "choose between 1 and 64 stable key columns",
        ));
    }
    let mut keys = HashSet::new();
    for key in &request.key_columns {
        if key.is_empty() || key.contains('\0') {
            return Err(HistoryError::invalid(
                "key_columns",
                "key columns must be nonempty and NUL-free",
            ));
        }
        if !keys.insert(key) {
            return Err(HistoryError::invalid(
                "key_columns",
                format!("duplicate chosen key column `{key}`"),
            ));
        }
    }
    if request.options.row_budget == 0 || request.options.row_budget >= i64::MAX as u64 {
        return Err(HistoryError::invalid(
            "row_budget",
            "row budget must be positive and leave room for a one-row overflow probe",
        ));
    }
    if request.options.diff_limit > MAX_HISTORY_DIFF_LIMIT {
        return Err(HistoryError::invalid(
            "diff_limit",
            format!("diff limit must be at most {MAX_HISTORY_DIFF_LIMIT}"),
        ));
    }
    if let Some(filter) = &request.options.filter {
        validate_filter(filter)?;
    }
    Ok(())
}

fn validate_filter(filter: &str) -> HistoryResult<()> {
    if filter.trim().is_empty() || filter.len() > MAX_SQL_BYTES || filter.contains('\0') {
        return Err(HistoryError::invalid(
            "filter",
            "filter must be nonempty, bounded, and NUL-free",
        ));
    }
    let dialect = GenericDialect {};
    let tokens = Tokenizer::new(&dialect, filter)
        .tokenize()
        .map_err(|error| HistoryError::invalid("filter", format!("invalid SQL filter: {error}")))?;
    if tokens.iter().any(|token| {
        matches!(
            token,
            Token::Whitespace(
                Whitespace::SingleLineComment { .. } | Whitespace::MultiLineComment(_)
            )
        )
    }) {
        return Err(HistoryError::invalid(
            "filter",
            "SQL comments are not allowed in history comparison filters",
        ));
    }
    let mut parser = Parser::new(&dialect)
        .try_with_sql(filter)
        .map_err(|error| HistoryError::invalid("filter", format!("invalid SQL filter: {error}")))?;
    parser
        .parse_expr()
        .map_err(|error| HistoryError::invalid("filter", format!("invalid SQL filter: {error}")))?;
    if parser.peek_token().token != Token::EOF {
        return Err(HistoryError::invalid(
            "filter",
            "filter must be a single SQL boolean expression without trailing clauses",
        ));
    }
    Ok(())
}

fn ensure_exact_version(metadata: &SchemaMetadata, requested: u64) -> HistoryResult<()> {
    if metadata.resolved_version != requested {
        return Err(HistoryError::invalid(
            "version",
            format!(
                "requested retained version {requested}, but resolved {}",
                metadata.resolved_version
            ),
        ));
    }
    Ok(())
}

fn validate_keys(
    request: &HistoryCompareRequest,
    before: &SchemaMetadata,
    after: &SchemaMetadata,
) -> HistoryResult<BTreeMap<String, crate::DataType>> {
    let mut indices = BTreeMap::new();
    for column in &request.key_columns {
        let before_field = before.arrow_schema.field_with_name(column).map_err(|_| {
            HistoryError::invalid(
                "key_columns",
                format!(
                    "key column `{column}` is absent at version {}",
                    request.before_version
                ),
            )
        })?;
        let after_field = after.arrow_schema.field_with_name(column).map_err(|_| {
            HistoryError::invalid(
                "key_columns",
                format!(
                    "key column `{column}` is absent at version {}",
                    request.after_version
                ),
            )
        })?;
        if before_field.data_type() != after_field.data_type() {
            return Err(HistoryError::KeyTypeMismatch {
                column: column.clone(),
                before_version: request.before_version,
                after_version: request.after_version,
                before: before_field.data_type().clone(),
                after: after_field.data_type().clone(),
            });
        }
        indices.insert(column.clone(), before_field.data_type().clone());
    }
    Ok(indices)
}

async fn sorted_version_stream(
    adapter: &LanceAdapter,
    request: &HistoryCompareRequest,
    version: u64,
    _key_indices: &BTreeMap<String, crate::DataType>,
    cancellation: &CancellationToken,
) -> HistoryResult<BatchStream> {
    let order = request
        .key_columns
        .iter()
        .map(|column| format!("{} ASC NULLS FIRST", quote_identifier(column)))
        .collect::<Vec<_>>()
        .join(", ");
    let predicate = request
        .options
        .filter
        .as_ref()
        .map(|filter| format!(" WHERE ({filter})"))
        .unwrap_or_default();
    let sql = format!(
        "SELECT * FROM history_source{predicate} ORDER BY {order} LIMIT {}",
        request.options.row_budget + 1
    );
    let result = adapter
        .execute_sql(
            SqlRequest::new(
                sql,
                vec![SqlTable {
                    table: request.table.clone(),
                    alias: Some("history_source".to_owned()),
                    version: Some(version),
                }],
            ),
            cancellation.clone(),
        )
        .await?;
    Ok(result.stream)
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

struct AlignedColumn {
    name: String,
    before_index: Option<usize>,
    after_index: Option<usize>,
    same_type: bool,
}

fn align_columns(before: &Schema, after: &Schema) -> Vec<AlignedColumn> {
    let names = before
        .fields()
        .iter()
        .chain(after.fields().iter())
        .map(|field| field.name().as_str())
        .collect::<BTreeSet<_>>();
    names
        .into_iter()
        .map(|name| {
            let before_index = before.index_of(name).ok();
            let after_index = after.index_of(name).ok();
            let same_type = match (before_index, after_index) {
                (Some(bi), Some(ai)) => before.field(bi).data_type() == after.field(ai).data_type(),
                _ => false,
            };
            AlignedColumn {
                name: name.to_owned(),
                before_index,
                after_index,
                same_type,
            }
        })
        .collect()
}

struct Merged {
    before_budget_exceeded: bool,
    after_budget_exceeded: bool,
    before_rows: u64,
    after_rows: u64,
    counts: HistoryDiffCounts,
    records: Vec<HistoryRecordDiff>,
    records_truncated: bool,
}

async fn merge(
    mut before_source: BatchSource,
    mut before_state: CursorState,
    mut after_source: BatchSource,
    mut after_state: CursorState,
    aligned: &[AlignedColumn],
    diff_limit: usize,
    include_unchanged: bool,
) -> HistoryResult<Merged> {
    let mut merged = Merged {
        before_budget_exceeded: false,
        after_budget_exceeded: false,
        before_rows: 0,
        after_rows: 0,
        counts: HistoryDiffCounts::default(),
        records: Vec::new(),
        records_truncated: false,
    };

    loop {
        if !before_state.finished
            && before_source.needs_batch(before_state.row)
            && !before_source.load_next_batch(&mut before_state).await?
        {
            before_state.finished = true;
        }
        if !after_state.finished
            && after_source.needs_batch(after_state.row)
            && !after_source.load_next_batch(&mut after_state).await?
        {
            after_state.finished = true;
        }
        if before_state.finished && after_state.finished {
            break;
        }

        let before_batch = (!before_state.finished)
            .then_some(before_source.current_batch.as_ref())
            .flatten();
        let after_batch = (!after_state.finished)
            .then_some(after_source.current_batch.as_ref())
            .flatten();
        let mut before_fmt = before_batch.map(|batch| BatchFormatters::new(&batch.batch));
        let mut after_fmt = after_batch.map(|batch| BatchFormatters::new(&batch.batch));

        loop {
            let has_before = match (before_batch, before_fmt.as_mut()) {
                (Some(batch), Some(fmt)) if before_state.row < batch.batch.num_rows() => {
                    before_state.validate_current_row(batch, &before_source.type_tags, fmt)?
                }
                _ => false,
            };
            if !before_state.finished && !has_before {
                break;
            }
            let has_after = match (after_batch, after_fmt.as_mut()) {
                (Some(batch), Some(fmt)) if after_state.row < batch.batch.num_rows() => {
                    after_state.validate_current_row(batch, &after_source.type_tags, fmt)?
                }
                _ => false,
            };
            if !after_state.finished && !has_after {
                break;
            }

            match (has_before, has_after) {
                (true, true) => {
                    let bb = before_batch.expect("has_before implies batch");
                    let ab = after_batch.expect("has_after implies batch");
                    let br = before_state.row;
                    let ar = after_state.row;
                    match compare_keys(
                        bb,
                        br,
                        &before_state.key_indices,
                        ab,
                        ar,
                        &after_state.key_indices,
                    ) {
                        Ordering::Less => {
                            merged.counts.removed += 1;
                            if merged.records.len() < diff_limit {
                                let bf = before_fmt.as_mut().expect("before formatter");
                                merged.records.push(materialize_removed(
                                    bb,
                                    br,
                                    &before_state.key_indices,
                                    &before_source.column_names,
                                    &before_source.type_tags,
                                    bf,
                                )?);
                            } else {
                                merged.records_truncated = true;
                            }
                            before_state.consume_row();
                        }
                        Ordering::Greater => {
                            merged.counts.added += 1;
                            if merged.records.len() < diff_limit {
                                let af = after_fmt.as_mut().expect("after formatter");
                                merged.records.push(materialize_added(
                                    ab,
                                    ar,
                                    &after_state.key_indices,
                                    &after_source.column_names,
                                    &after_source.type_tags,
                                    af,
                                )?);
                            } else {
                                merged.records_truncated = true;
                            }
                            after_state.consume_row();
                        }
                        Ordering::Equal => {
                            if merged.records.len() >= diff_limit {
                                if row_has_changes(bb, br, ab, ar, aligned) {
                                    merged.counts.changed += 1;
                                    merged.records_truncated = true;
                                } else {
                                    merged.counts.unchanged += 1;
                                    if include_unchanged {
                                        merged.records_truncated = true;
                                    }
                                }
                            } else {
                                let bf = before_fmt.as_mut().expect("before formatter");
                                let af = after_fmt.as_mut().expect("after formatter");
                                let fields = changed_fields(
                                    bb,
                                    br,
                                    &before_source.type_tags,
                                    bf,
                                    ab,
                                    ar,
                                    &after_source.type_tags,
                                    af,
                                    aligned,
                                )?;
                                if fields.is_empty() {
                                    merged.counts.unchanged += 1;
                                    if include_unchanged {
                                        let key = materialize_key(
                                            bb,
                                            br,
                                            &before_state.key_indices,
                                            &before_source.type_tags,
                                            bf,
                                        )?;
                                        merged.records.push(HistoryRecordDiff {
                                            key,
                                            change: HistoryChange::Unchanged,
                                            before: None,
                                            after: None,
                                            fields,
                                        });
                                    }
                                } else {
                                    merged.counts.changed += 1;
                                    let key = materialize_key(
                                        bb,
                                        br,
                                        &before_state.key_indices,
                                        &before_source.type_tags,
                                        bf,
                                    )?;
                                    let before_record = materialize_record(
                                        bb,
                                        br,
                                        &before_source.column_names,
                                        &before_source.type_tags,
                                        bf,
                                    )?;
                                    let after_record = materialize_record(
                                        ab,
                                        ar,
                                        &after_source.column_names,
                                        &after_source.type_tags,
                                        af,
                                    )?;
                                    merged.records.push(HistoryRecordDiff {
                                        key,
                                        change: HistoryChange::Changed,
                                        before: Some(before_record),
                                        after: Some(after_record),
                                        fields,
                                    });
                                }
                            }
                            before_state.consume_row();
                            after_state.consume_row();
                        }
                    }
                }
                (true, false) => {
                    let bb = before_batch.expect("has_before implies batch");
                    let br = before_state.row;
                    merged.counts.removed += 1;
                    if merged.records.len() < diff_limit {
                        let bf = before_fmt.as_mut().expect("before formatter");
                        merged.records.push(materialize_removed(
                            bb,
                            br,
                            &before_state.key_indices,
                            &before_source.column_names,
                            &before_source.type_tags,
                            bf,
                        )?);
                    } else {
                        merged.records_truncated = true;
                    }
                    before_state.consume_row();
                }
                (false, true) => {
                    let ab = after_batch.expect("has_after implies batch");
                    let ar = after_state.row;
                    merged.counts.added += 1;
                    if merged.records.len() < diff_limit {
                        let af = after_fmt.as_mut().expect("after formatter");
                        merged.records.push(materialize_added(
                            ab,
                            ar,
                            &after_state.key_indices,
                            &after_source.column_names,
                            &after_source.type_tags,
                            af,
                        )?);
                    } else {
                        merged.records_truncated = true;
                    }
                    after_state.consume_row();
                }
                (false, false) => break,
            }
        }
    }

    merged.before_rows = before_state.rows;
    merged.after_rows = after_state.rows;
    merged.before_budget_exceeded = before_state.exceeded;
    merged.after_budget_exceeded = after_state.exceeded;
    Ok(merged)
}

fn compare_keys(
    before: &EncodedBatch,
    before_row: usize,
    before_key_indices: &[usize],
    after: &EncodedBatch,
    after_row: usize,
    after_key_indices: &[usize],
) -> Ordering {
    for (&bi, &ai) in before_key_indices.iter().zip(after_key_indices.iter()) {
        let ord = before
            .encoded(bi, before_row)
            .cmp(after.encoded(ai, after_row));
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

fn row_has_changes(
    before: &EncodedBatch,
    before_row: usize,
    after: &EncodedBatch,
    after_row: usize,
    aligned: &[AlignedColumn],
) -> bool {
    for column in aligned {
        match (column.before_index, column.after_index) {
            (Some(bi), Some(ai)) => {
                if !column.same_type
                    || before.encoded(bi, before_row) != after.encoded(ai, after_row)
                {
                    return true;
                }
            }
            (Some(_), None) | (None, Some(_)) => return true,
            (None, None) => unreachable!("column came from at least one schema"),
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn changed_fields(
    before: &EncodedBatch,
    before_row: usize,
    before_type_tags: &[String],
    before_fmt: &mut BatchFormatters<'_>,
    after: &EncodedBatch,
    after_row: usize,
    after_type_tags: &[String],
    after_fmt: &mut BatchFormatters<'_>,
    aligned: &[AlignedColumn],
) -> HistoryResult<Vec<HistoryFieldChange>> {
    let mut changes = Vec::new();
    for column in aligned {
        let change = match (column.before_index, column.after_index) {
            (None, Some(_)) => HistoryChange::Added,
            (Some(_), None) => HistoryChange::Removed,
            (Some(bi), Some(ai)) => {
                if column.same_type
                    && before.encoded(bi, before_row) == after.encoded(ai, after_row)
                {
                    continue;
                }
                HistoryChange::Changed
            }
            (None, None) => unreachable!("column came from at least one schema"),
        };
        changes.push(HistoryFieldChange {
            column: column.name.clone(),
            change,
            before: column
                .before_index
                .map(|index| {
                    materialize_value(
                        before,
                        before_row,
                        index,
                        &before_type_tags[index],
                        before_fmt,
                    )
                })
                .transpose()?,
            after: column
                .after_index
                .map(|index| {
                    materialize_value(after, after_row, index, &after_type_tags[index], after_fmt)
                })
                .transpose()?,
        });
    }
    Ok(changes)
}

fn materialize_added(
    batch: &EncodedBatch,
    row: usize,
    key_indices: &[usize],
    column_names: &[String],
    type_tags: &[String],
    fmt: &mut BatchFormatters<'_>,
) -> HistoryResult<HistoryRecordDiff> {
    Ok(HistoryRecordDiff {
        key: materialize_key(batch, row, key_indices, type_tags, fmt)?,
        change: HistoryChange::Added,
        before: None,
        after: Some(materialize_record(
            batch,
            row,
            column_names,
            type_tags,
            fmt,
        )?),
        fields: Vec::new(),
    })
}

fn materialize_removed(
    batch: &EncodedBatch,
    row: usize,
    key_indices: &[usize],
    column_names: &[String],
    type_tags: &[String],
    fmt: &mut BatchFormatters<'_>,
) -> HistoryResult<HistoryRecordDiff> {
    Ok(HistoryRecordDiff {
        key: materialize_key(batch, row, key_indices, type_tags, fmt)?,
        change: HistoryChange::Removed,
        before: Some(materialize_record(
            batch,
            row,
            column_names,
            type_tags,
            fmt,
        )?),
        after: None,
        fields: Vec::new(),
    })
}

fn materialize_value(
    batch: &EncodedBatch,
    row: usize,
    column: usize,
    type_tag: &str,
    fmt: &mut BatchFormatters<'_>,
) -> HistoryResult<HistoryValue> {
    let text = fmt.format_cell(column, row)?;
    Ok(HistoryValue::from_parts(
        batch.batch.column(column).data_type().clone(),
        type_tag.to_owned(),
        batch.encoded(column, row).to_vec(),
        text,
    ))
}

fn materialize_key(
    batch: &EncodedBatch,
    row: usize,
    key_indices: &[usize],
    type_tags: &[String],
    fmt: &mut BatchFormatters<'_>,
) -> HistoryResult<HistoryKey> {
    let mut values = Vec::with_capacity(key_indices.len());
    for &index in key_indices {
        values.push(materialize_value(
            batch,
            row,
            index,
            &type_tags[index],
            fmt,
        )?);
    }
    Ok(HistoryKey { values })
}

fn materialize_record(
    batch: &EncodedBatch,
    row: usize,
    column_names: &[String],
    type_tags: &[String],
    fmt: &mut BatchFormatters<'_>,
) -> HistoryResult<HistoryRecord> {
    let mut values = BTreeMap::new();
    for (index, name) in column_names.iter().enumerate() {
        values.insert(
            name.clone(),
            materialize_value(batch, row, index, &type_tags[index], fmt)?,
        );
    }
    Ok(HistoryRecord { values })
}

struct CursorState {
    version: u64,
    key_columns: Vec<String>,
    key_indices: Vec<usize>,
    budget: u64,
    row: usize,
    row_validated: bool,
    rows: u64,
    exceeded: bool,
    finished: bool,
    previous_key: Option<Vec<Vec<u8>>>,
}

impl CursorState {
    fn new(
        version: u64,
        key_columns: Vec<String>,
        schema: &Schema,
        budget: u64,
    ) -> HistoryResult<Self> {
        let key_indices = key_columns
            .iter()
            .map(|column| {
                schema.index_of(column).map_err(|_| {
                    HistoryError::invalid(
                        "key_columns",
                        format!("key column `{column}` is absent at version {version}"),
                    )
                })
            })
            .collect::<HistoryResult<Vec<_>>>()?;
        Ok(Self {
            version,
            key_columns,
            key_indices,
            budget,
            row: 0,
            row_validated: false,
            rows: 0,
            exceeded: false,
            finished: false,
            previous_key: None,
        })
    }

    fn validate_current_row(
        &mut self,
        batch: &EncodedBatch,
        type_tags: &[String],
        fmt: &mut BatchFormatters<'_>,
    ) -> HistoryResult<bool> {
        if self.finished {
            return Ok(false);
        }
        if self.row_validated {
            return Ok(true);
        }
        let row = self.row;
        for (pos, &index) in self.key_indices.iter().enumerate() {
            if batch.batch.column(index).is_null(row) {
                return Err(HistoryError::NullKey {
                    version: self.version,
                    column: self.key_columns[pos].clone(),
                });
            }
        }
        if let Some(prev) = &self.previous_key
            && prev
                .iter()
                .zip(&self.key_indices)
                .all(|(expected, &idx)| expected.as_slice() == batch.encoded(idx, row))
        {
            let key = materialize_key(batch, row, &self.key_indices, type_tags, fmt)?;
            return Err(HistoryError::DuplicateKey {
                version: self.version,
                key,
            });
        }
        if self.rows == self.budget {
            self.finished = true;
            self.exceeded = true;
            return Ok(false);
        }
        match &mut self.previous_key {
            Some(prev) => {
                for (slot, &idx) in prev.iter_mut().zip(&self.key_indices) {
                    slot.clear();
                    slot.extend_from_slice(batch.encoded(idx, row));
                }
            }
            None => {
                self.previous_key = Some(
                    self.key_indices
                        .iter()
                        .map(|&idx| batch.encoded(idx, row).to_vec())
                        .collect(),
                );
            }
        }
        self.rows += 1;
        self.row_validated = true;
        Ok(true)
    }

    fn consume_row(&mut self) {
        self.row += 1;
        self.row_validated = false;
    }
}

struct BatchSource {
    stream: BatchStream,
    converters: Vec<RowConverter>,
    type_tags: Vec<String>,
    column_names: Vec<String>,
    current_batch: Option<EncodedBatch>,
}

impl BatchSource {
    fn new(stream: BatchStream, schema: &Schema) -> HistoryResult<Self> {
        let mut converters = Vec::with_capacity(schema.fields().len());
        let mut type_tags = Vec::with_capacity(schema.fields().len());
        let mut column_names = Vec::with_capacity(schema.fields().len());
        for field in schema.fields() {
            let converter = RowConverter::new(vec![SortField::new_with_options(
                field.data_type().clone(),
                sort_options(),
            )])
            .map_err(|error| HistoryError::arrow("create history row encoder", error))?;
            converters.push(converter);
            type_tags.push(canonical_type_tag(field.data_type()));
            column_names.push(field.name().clone());
        }
        Ok(Self {
            stream,
            converters,
            type_tags,
            column_names,
            current_batch: None,
        })
    }

    fn needs_batch(&self, row: usize) -> bool {
        self.current_batch
            .as_ref()
            .is_none_or(|batch| row >= batch.batch.num_rows())
    }

    async fn load_next_batch(&mut self, state: &mut CursorState) -> HistoryResult<bool> {
        loop {
            let Some(batch) = self.stream.next().await else {
                self.current_batch = None;
                return Ok(false);
            };
            let batch = batch?;
            if batch.num_rows() == 0 {
                continue;
            }
            if batch.num_columns() != self.converters.len() {
                return Err(HistoryError::invalid(
                    "key_columns",
                    "sorted stream batch schema does not match version schema",
                ));
            }
            let mut encoded = Vec::with_capacity(batch.num_columns());
            for (column, converter) in batch.columns().iter().zip(&self.converters) {
                encoded.push(
                    converter
                        .convert_columns(std::slice::from_ref(column))
                        .map_err(|error| {
                            HistoryError::arrow("encode history record batch", error)
                        })?,
                );
            }
            self.current_batch = Some(EncodedBatch { batch, encoded });
            state.row = 0;
            state.row_validated = false;
            return Ok(true);
        }
    }
}

struct EncodedBatch {
    batch: RecordBatch,
    encoded: Vec<Rows>,
}

impl EncodedBatch {
    fn encoded(&self, column: usize, row: usize) -> &[u8] {
        self.encoded[column].row(row).data()
    }
}

struct BatchFormatters<'a> {
    batch: &'a RecordBatch,
    formatters: Vec<Option<ArrayFormatter<'a>>>,
}

impl<'a> BatchFormatters<'a> {
    fn new(batch: &'a RecordBatch) -> Self {
        Self {
            batch,
            formatters: (0..batch.num_columns()).map(|_| None).collect(),
        }
    }

    fn format_cell(&mut self, column: usize, row: usize) -> HistoryResult<String> {
        if self.formatters[column].is_none() {
            let formatter = ArrayFormatter::try_new(
                self.batch.column(column).as_ref(),
                &FormatOptions::default(),
            )
            .map_err(|error| HistoryError::arrow("format history value", error))?;
            self.formatters[column] = Some(formatter);
        }
        Ok(self.formatters[column]
            .as_ref()
            .expect("formatter initialized above")
            .value(row)
            .to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_validator_accepts_boolean_expressions_and_rejects_breakouts() {
        for valid in [
            "id > 1 AND status = 'open'",
            "category IN ('a', 'b') OR score >= 0.5",
            "note = 'contains -- inside string'",
        ] {
            assert!(validate_filter(valid).is_ok(), "should accept `{valid}`");
        }
        for invalid in [
            "1 = 1 -- comment out order by",
            "1 = 1 /* block comment */",
            "1 = 1) UNION ALL SELECT * FROM history_source WHERE (1 = 1",
            "1 = 1 UNION ALL SELECT * FROM history_source",
            "1 = 1 ORDER BY id DESC",
            "1 = 1 LIMIT 999999",
            "1 = 1; DROP TABLE history_source",
            "",
            "   ",
        ] {
            assert!(
                matches!(
                    validate_filter(invalid),
                    Err(HistoryError::InvalidRequest {
                        parameter: "filter",
                        ..
                    })
                ),
                "should reject `{invalid}`"
            );
        }
    }
}
