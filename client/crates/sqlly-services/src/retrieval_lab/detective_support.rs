//! Row collection, fingerprints, SQL quoting and ranking helpers shared by the
//! Retrieval Detective's checks.

use super::*;

pub(super) async fn collect_search_rows(
    schema: SchemaRef,
    mut stream: BatchStream,
    max_rows: usize,
    score_column: &str,
    vector_column: &str,
    text_column: Option<&str>,
) -> std::result::Result<Vec<NativeHit>, String> {
    let distance_index = schema
        .index_of(score_column)
        .map_err(|error| error.to_string())?;
    let text_index = text_column
        .map(|column| schema.index_of(column).map_err(|error| error.to_string()))
        .transpose()?;
    let mut rows = Vec::new();
    while let Some(batch) = stream.next().await {
        let batch = batch.map_err(|error| error.to_string())?;
        if rows.len().saturating_add(batch.num_rows()) > max_rows {
            return Err(format!(
                "result exceeded the {max_rows}-row collection bound"
            ));
        }
        for row in 0..batch.num_rows() {
            let values = vec![
                sqlly_engines::lance::arrow::cell_value(batch.column(0).as_ref(), row),
                sqlly_engines::lance::arrow::cell_value(batch.column(distance_index).as_ref(), row),
            ];
            let mut hit = native_hit(values, row)?;
            hit.content_fingerprint = text_index
                .map(|index| {
                    content_fingerprint(&sqlly_engines::lance::arrow::cell_value(
                        batch.column(index).as_ref(),
                        row,
                    ))
                })
                .transpose()?
                .flatten();
            hit.vector_fingerprint = vector_fingerprint(&batch, row, vector_column)?;
            rows.push(hit);
        }
    }
    Ok(rows)
}

pub(super) fn content_fingerprint(
    value: &CellValue,
) -> std::result::Result<Option<[u8; 32]>, String> {
    let mut hash = Sha256::new();
    match value {
        CellValue::String(value) => {
            hash.update([1]);
            hash.update((value.len() as u64).to_le_bytes());
            hash.update(value.as_bytes());
        }
        CellValue::Null => hash.update([0]),
        other => {
            return Err(format!(
                "duplicate text evidence has unsupported value {other:?}"
            ));
        }
    }
    Ok(Some(hash.finalize().into()))
}

pub(super) fn vector_fingerprint(
    batch: &sqlly_lance::RecordBatch,
    row: usize,
    column: &str,
) -> std::result::Result<Option<[u8; 32]>, String> {
    let Some(column) = batch.column_by_name(column) else {
        return Ok(None);
    };
    let vector = column
        .as_any()
        .downcast_ref::<FixedSizeListArray>()
        .ok_or_else(|| "duplicate vector evidence requires a fixed-size list".to_owned())?;
    if vector.is_null(row) {
        return Ok(None);
    }
    let values = vector.value(row);
    let values = values
        .as_any()
        .downcast_ref::<Float32Array>()
        .ok_or_else(|| "duplicate vector evidence requires Float32 components".to_owned())?;
    let mut hash = Sha256::new();
    hash.update((values.len() as u64).to_le_bytes());
    for index in 0..values.len() {
        if values.is_null(index) {
            hash.update([0]);
        } else {
            hash.update([1]);
            hash.update(values.value(index).to_bits().to_le_bytes());
        }
    }
    Ok(Some(hash.finalize().into()))
}

pub(super) fn target_lookup_sql(
    case: &DetectiveCase,
    dimensions: usize,
    include_text: bool,
    filter: Option<&str>,
    id_type: Option<&DataType>,
) -> String {
    let id = quote_identifier(&case.target().id_column);
    let mut projections = vec![format!(
        "CAST({id} AS VARCHAR) AS {}",
        quote_identifier(ID_ALIAS)
    )];
    if include_text {
        let text = quote_identifier(
            case.target()
                .text_column
                .as_deref()
                .expect("text projection requested"),
        );
        projections.push(format!(
            "CASE WHEN {text} IS NULL THEN NULL WHEN length({text}) = 0 THEN FALSE ELSE TRUE END AS {}",
            quote_identifier(TEXT_ALIAS)
        ));
    }
    if dimensions > 0 {
        let vector = quote_identifier(
            case.original_run()
                .config()
                .vector_field
                .as_deref()
                .expect("raw vector field"),
        );
        projections.push(format!("{vector} AS {}", quote_identifier(VECTOR_ALIAS)));
    }
    let predicate = crate::lance_util::sql_id_eq_predicate(
        &case.target().id_column,
        case.target().record_id.as_str(),
        id_type,
    );
    let mut sql = format!(
        "SELECT {} FROM {} WHERE {predicate}",
        projections.join(", "),
        quote_identifier(SOURCE_ALIAS),
    );
    if let Some(filter) = filter {
        sql.push_str(" AND (");
        sql.push_str(filter);
        sql.push(')');
    }
    sql.push_str(&format!(" LIMIT {}", case.limits().max_target_matches + 1));
    sql
}

pub(super) fn scoped_table(case: &DetectiveCase) -> SqlTable {
    SqlTable {
        table: case.original_run().config().dataset.table.clone(),
        alias: Some(SOURCE_ALIAS.into()),
        version: Some(case.original_run().resolved_dataset().version),
    }
}

pub(super) fn quote_identifier(identifier: &str) -> String {
    crate::lance_util::sql_quote_ident(identifier)
}

#[allow(dead_code)]
pub(super) fn quote_literal(literal: &str) -> String {
    crate::lance_util::sql_quote_literal(literal)
}

pub(super) fn stable_id_mapping(schema: &SchemaMetadata, target: &DetectiveTarget) -> bool {
    schema
        .arrow_schema
        .field_with_name(&target.id_column)
        .is_ok_and(|field| {
            matches!(
                field.data_type(),
                DataType::Int8
                    | DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
                    | DataType::UInt8
                    | DataType::UInt16
                    | DataType::UInt32
                    | DataType::UInt64
                    | DataType::Utf8
                    | DataType::LargeUtf8
                    | DataType::Utf8View
            )
        })
}

pub(super) fn vector_schema(
    schema: &SchemaMetadata,
    config: &SearchConfig,
) -> std::result::Result<Option<usize>, String> {
    let Some(vector_field) = config.vector_field.as_deref() else {
        return Ok(None);
    };
    let field = schema
        .arrow_schema
        .field_with_name(vector_field)
        .map_err(|_| format!("vector column `{vector_field}` is absent at the selected version"))?;
    let DataType::FixedSizeList(element, dimensions) = field.data_type() else {
        return Err(format!(
            "vector column `{vector_field}` is not a fixed-size list"
        ));
    };
    if element.data_type() != &DataType::Float32 {
        return Err(format!(
            "vector column `{vector_field}` has unsupported element type {}",
            element.data_type()
        ));
    }
    let dimensions = usize::try_from(*dimensions)
        .map_err(|_| "vector column declares a negative dimension".to_owned())?;
    if dimensions == 0 {
        return Err("vector column declares zero dimensions".into());
    }
    let expected = config.model.as_ref().map(|model| model.dimensions);
    if expected != Some(dimensions) {
        return Err(format!(
            "vector column has {dimensions} dimensions but the frozen model declares {}",
            expected.unwrap_or(0)
        ));
    }
    Ok(Some(dimensions))
}

pub(super) fn vector_schema_actual(
    schema: &SchemaMetadata,
    config: &SearchConfig,
) -> Option<Value> {
    let field = schema
        .arrow_schema
        .field_with_name(config.vector_field.as_deref()?)
        .ok()?;
    Some(json!({"data_type": field.data_type().to_string(), "nullable": field.is_nullable()}))
}

pub(super) fn raw_vector_parts(config: &SearchConfig) -> Option<(&[f64], &str, VectorMetric)> {
    if config.mode != SearchMode::RawVector {
        return None;
    }
    let SearchInput::Vector(vector) = &config.input else {
        return None;
    };
    Some((vector, config.vector_field.as_deref()?, config.metric?))
}

pub(super) fn vector_row_actual(row: &TargetRow) -> Value {
    let null_indices: Vec<_> = row
        .vector
        .iter()
        .enumerate()
        .filter_map(|(index, value)| value.is_none().then_some(index))
        .collect();
    let non_finite_indices: Vec<_> = row
        .vector
        .iter()
        .enumerate()
        .filter_map(|(index, value)| {
            value
                .is_some_and(|value| !value.is_finite())
                .then_some(index)
        })
        .collect();
    json!({
        "record_id": row.id,
        "dimensions": row.vector.len(),
        "null_component_indices": null_indices,
        "non_finite_component_indices": non_finite_indices,
    })
}

pub(super) fn target_dependency_unavailable(
    run_id: RunId,
    check_id: CheckId,
    reason: &str,
) -> DiagnosticEvidence {
    DiagnosticEvidence::not_available(
        run_id,
        check_id,
        EvidenceSource::Counterfactual,
        EvidenceUnavailable::Unknown {
            reason: reason.to_owned(),
        },
    )
}

pub(super) fn native_hit(
    values: Vec<CellValue>,
    row_index: usize,
) -> std::result::Result<NativeHit, String> {
    let record_id = match values.first() {
        Some(CellValue::String(value)) => Some(value.clone()),
        Some(CellValue::I64(value)) => Some(value.to_string()),
        Some(CellValue::Null) => None,
        other => {
            return Err(format!(
                "search row {row_index} has unsupported stable ID {other:?}"
            ));
        }
    };
    let (distance, non_finite_distance) = match values.get(1) {
        Some(CellValue::F64(value)) if value.is_finite() => (Some(*value), false),
        Some(CellValue::F64(_)) => (None, true),
        Some(CellValue::Null) | None => (None, false),
        other => {
            return Err(format!(
                "search row {row_index} has unsupported distance {other:?}"
            ));
        }
    };
    Ok(NativeHit {
        record_id,
        distance,
        non_finite_distance,
        content_fingerprint: None,
        vector_fingerprint: None,
    })
}

pub(super) fn duplicate_analysis(case: &DetectiveCase, rows: &[NativeHit]) -> Value {
    let target = case.target().record_id.as_str();
    let cutoff = case.original_run().config().top_k;
    let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    let mut content_groups: BTreeMap<[u8; 32], Vec<(usize, &str)>> = BTreeMap::new();
    let mut vector_groups: BTreeMap<[u8; 32], Vec<(usize, &str)>> = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut seen_content = BTreeSet::new();
    let mut deduplicated = Vec::new();
    // Ranks of the rows deduplication drops: only those ahead of the
    // target can have pushed it down.
    let mut dropped_ranks = Vec::new();
    let mut unmappable_rows = 0;
    for (index, row) in rows.iter().enumerate() {
        if let Some(id) = row.record_id.as_deref() {
            groups.entry(id).or_default().push(index + 1);
            if let Some(content) = row.content_fingerprint {
                content_groups
                    .entry(content)
                    .or_default()
                    .push((index + 1, id));
            }
            if let Some(vector) = row.vector_fingerprint {
                vector_groups
                    .entry(vector)
                    .or_default()
                    .push((index + 1, id));
            }
            let content_key = (row.content_fingerprint, row.vector_fingerprint);
            let has_content_evidence = content_key.0.is_some() || content_key.1.is_some();
            let duplicate =
                !seen.insert(id) || (has_content_evidence && !seen_content.insert(content_key));
            if duplicate {
                dropped_ranks.push(index + 1);
            } else {
                deduplicated.push(id);
            }
        } else {
            unmappable_rows += 1;
        }
    }
    let duplicates: Vec<_> = groups
        .iter()
        .filter(|(_, ranks)| ranks.len() > 1)
        .map(|(id, ranks)| json!({"record_id": id, "count": ranks.len(), "ranks": ranks}))
        .collect();
    let duplicate_groups = |groups: BTreeMap<[u8; 32], Vec<(usize, &str)>>| {
        groups
            .into_iter()
            .filter(|(_, rows)| rows.len() > 1)
            .map(|(_, rows)| {
                json!({
                    "record_ids": rows.iter().map(|(_, id)| id).collect::<Vec<_>>(),
                    "ranks": rows.iter().map(|(rank, _)| rank).collect::<Vec<_>>(),
                })
            })
            .collect::<Vec<_>>()
    };
    let content_duplicates = duplicate_groups(content_groups);
    let vector_duplicates = duplicate_groups(vector_groups);
    let exact_rank = rows
        .iter()
        .position(|row| row.record_id.as_deref() == Some(target))
        .map(|index| index + 1);
    let deduplicated_rank = deduplicated
        .iter()
        .position(|id| *id == target)
        .map(|index| index + 1);
    let dropped_ahead_of_target = dropped_ranks
        .iter()
        .filter(|rank| exact_rank.is_none_or(|target_rank| **rank < target_rank))
        .count();
    let original_present = hit_rank(
        case.original_run().outcome().observed_hits(),
        &case.target().record_id,
    )
    .is_some();
    json!({
        "duplicate_group_count": duplicates.len(),
        "duplicate_groups": duplicates,
        "duplicate_content_group_count": content_duplicates.len(),
        "duplicate_content_groups": content_duplicates,
        "duplicate_vector_group_count": vector_duplicates.len(),
        "duplicate_vector_groups": vector_duplicates,
        "duplicate_rows_ahead_of_target": dropped_ahead_of_target,
        "unmappable_row_count": unmappable_rows,
        "target_exact_rank": exact_rank,
        "target_deduplicated_rank": deduplicated_rank,
        "original_top_k": cutoff,
        "target_present_in_original": original_present,
        "target_enters_cutoff_after_deduplication": !original_present
            && deduplicated_rank.is_some_and(|rank| rank <= cutoff)
            && exact_rank.is_none_or(|rank| rank > cutoff),
        "deduplicated_top_k_ids": deduplicated.into_iter().take(cutoff).collect::<Vec<_>>(),
        "non_finite_distance_row_count": rows.iter().filter(|row| row.non_finite_distance).count(),
        "deduplication_rule": "first_occurrence_per_stable_id_or_exact_text_and_vector",
        "exact_rows_examined": rows.len(),
        "exact_row_limit": case.limits().max_exact_rows,
    })
}

pub(super) fn combined_filter(filters: &[FilterSpec], stage: FilterStage) -> Option<String> {
    let expressions: Vec<_> = filters
        .iter()
        .filter(|filter| filter.stage == stage)
        .map(|filter| format!("({})", filter.expression))
        .collect();
    (!expressions.is_empty()).then(|| expressions.join(" AND "))
}

pub(super) fn combined_filters(filters: &[FilterSpec]) -> String {
    filters
        .iter()
        .map(|filter| format!("({})", filter.expression))
        .collect::<Vec<_>>()
        .join(" AND ")
}

pub(super) fn stage_outcomes_changed(observations: &[Value]) -> bool {
    for stage in [FilterStage::PreFilter, FilterStage::PostFilter] {
        let runs: Vec<_> = observations
            .iter()
            .filter(|observation| observation["original_stage"] == json!(stage))
            .collect();
        if runs.len() == 2 && runs[0]["ordered_ids"] != runs[1]["ordered_ids"] {
            return true;
        }
    }
    false
}

pub(super) fn hit_rank(hits: &[SearchHit], target: &RecordId) -> Option<usize> {
    hits.iter()
        .position(|hit| &hit.record_id == target)
        .map(|index| index + 1)
}

pub(super) fn native_hit_rank(hits: &[NativeHit], target: &RecordId) -> Option<usize> {
    hits.iter()
        .position(|hit| hit.record_id.as_deref() == Some(target.as_str()))
        .map(|index| index + 1)
}

pub(super) fn native_ids(hits: &[NativeHit]) -> Vec<Option<&str>> {
    hits.iter().map(|hit| hit.record_id.as_deref()).collect()
}

pub(super) fn outcome_name(run: &sqlly_retrieval::SearchRun) -> &'static str {
    match run.outcome() {
        sqlly_retrieval::SearchOutcome::Succeeded { .. } => "succeeded",
        sqlly_retrieval::SearchOutcome::Failed { .. } => "failed",
        sqlly_retrieval::SearchOutcome::Cancelled { .. } => "cancelled",
        sqlly_retrieval::SearchOutcome::Partial { .. } => "partial",
    }
}

pub(super) fn query_indices_for(builder: &ReportBuilder, check: &str) -> Vec<usize> {
    builder
        .queries
        .iter()
        .enumerate()
        .filter_map(|(index, query)| (query.check_id.as_str() == check).then_some(index))
        .collect()
}

pub(super) fn target_query_indices(builder: &ReportBuilder, check: &str) -> Vec<usize> {
    builder
        .queries
        .iter()
        .enumerate()
        .filter_map(|(index, query)| {
            (query.kind == CounterfactualQueryKind::TargetLookup
                && query.check_id.as_str() == check)
                .then_some(index)
        })
        .collect()
}
