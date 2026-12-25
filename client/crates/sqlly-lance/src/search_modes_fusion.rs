//! Hybrid search fusion (reciprocal-rank fusion and weighted linear score fusion)
//! of the vector and full-text component lists, keeping each component's rank
//! and score as evidence.

use super::*;

/// Alias for [`FusionStrategy`] used by hybrid search fusion helpers.
#[allow(dead_code)]
pub type HybridFusionStrategy = FusionStrategy;

#[derive(Debug)]
pub(super) struct ComponentEvidence {
    rank: u32,
    score: Option<f32>,
    source_row: usize,
}

#[derive(Debug)]
pub(super) struct FusedRow {
    row_id: u64,
    vector: Option<ComponentEvidence>,
    full_text: Option<ComponentEvidence>,
    relevance: f64,
}

impl FusedRow {
    fn new(row_id: u64) -> Self {
        Self {
            row_id,
            vector: None,
            full_text: None,
            relevance: 0.0,
        }
    }
}

pub(super) fn fuse_hybrid(
    vector: &RecordBatch,
    full_text: &RecordBatch,
    data_fields: &[FieldRef],
    k: usize,
    strategy: FusionStrategy,
    table: &str,
) -> Result<RecordBatch> {
    let vector_hits = component_hits(vector, "_distance", table, "vector")?;
    let full_text_hits = component_hits(full_text, NATIVE_FTS_SCORE_COLUMN, table, "full-text")?;

    let mut rows =
        HashMap::<u64, FusedRow>::with_capacity(vector_hits.len() + full_text_hits.len());
    let vector_scores = vector_hits
        .iter()
        .filter_map(|(_, score, _)| *score)
        .collect::<Vec<_>>();
    let fts_scores = full_text_hits
        .iter()
        .filter_map(|(_, score, _)| *score)
        .collect::<Vec<_>>();

    let rankings = [
        ranking_list("vector", &vector_hits),
        ranking_list("full-text", &full_text_hits),
    ];
    add_component_evidence(&mut rows, vector_hits, table, "vector", |row| {
        &mut row.vector
    })?;
    add_component_evidence(&mut rows, full_text_hits, table, "full-text", |row| {
        &mut row.full_text
    })?;

    let rows: Vec<FusedRow> = match strategy {
        FusionStrategy::Rrf { k: rrf_k } => {
            if !rrf_k.is_finite() || rrf_k <= 0.0 {
                return Err(LanceError::invalid_input(
                    "fusion.k",
                    "RRF k must be a finite value greater than zero",
                ));
            }
            let is_exact_u32 = rrf_k.fract() == 0.0 && rrf_k >= 1.0 && rrf_k <= u32::MAX as f32;
            if is_exact_u32 {
                let fused = sqlly_retrieval::reciprocal_rank_fusion(&rankings, rrf_k as u32)
                    .map_err(|error| LanceError::MetadataUnavailable {
                        table: table.to_owned(),
                        metadata: "hybrid fusion",
                        reason: error.to_string(),
                    })?;
                fused
                    .into_iter()
                    .take(k)
                    .map(|record| {
                        let row_id = record
                            .record_id
                            .as_str()
                            .parse::<u64>()
                            .expect("fusion IDs are formatted row IDs");
                        let mut row = rows.remove(&row_id).expect("every fused ID has evidence");
                        row.relevance = record.score;
                        row
                    })
                    .collect()
            } else {
                let k_f64 = f64::from(rrf_k);
                let mut scored: Vec<FusedRow> = rows
                    .into_values()
                    .map(|mut row| {
                        let mut score = 0.0_f64;
                        if let Some(ev) = &row.vector {
                            score += 1.0 / (k_f64 + f64::from(ev.rank));
                        }
                        if let Some(ev) = &row.full_text {
                            score += 1.0 / (k_f64 + f64::from(ev.rank));
                        }
                        row.relevance = score;
                        row
                    })
                    .collect();
                scored.sort_by(|a, b| {
                    b.relevance
                        .total_cmp(&a.relevance)
                        .then_with(|| a.row_id.cmp(&b.row_id))
                });
                scored.truncate(k);
                scored
            }
        }
        FusionStrategy::Linear { vector_weight } => {
            if !vector_weight.is_finite() || !(0.0..=1.0).contains(&vector_weight) {
                return Err(LanceError::invalid_input(
                    "fusion.vector_weight",
                    "linear fusion vector_weight must be a finite value in 0.0..=1.0",
                ));
            }
            let w_vec = f64::from(vector_weight);
            let w_fts = 1.0 - w_vec;
            let vec_range = min_max(&vector_scores);
            let fts_range = min_max(&fts_scores);

            let mut scored: Vec<FusedRow> = rows
                .into_values()
                .map(|mut row| {
                    let vec_sim = row
                        .vector
                        .as_ref()
                        .and_then(|ev| ev.score)
                        .map(|d| normalize_distance_to_similarity(d, vec_range))
                        .unwrap_or(0.0);
                    let fts_sim = row
                        .full_text
                        .as_ref()
                        .and_then(|ev| ev.score)
                        .map(|s| normalize_score(s, fts_range))
                        .unwrap_or(0.0);
                    row.relevance = w_vec * vec_sim + w_fts * fts_sim;
                    row
                })
                .collect();
            scored.sort_by(|a, b| {
                b.relevance
                    .total_cmp(&a.relevance)
                    .then_with(|| a.row_id.cmp(&b.row_id))
            });
            scored.truncate(k);
            scored
        }
    };

    let interleave_indices = rows
        .iter()
        .map(|row| {
            row.vector
                .as_ref()
                .map(|evidence| (0, evidence.source_row))
                .or_else(|| {
                    row.full_text
                        .as_ref()
                        .map(|evidence| (1, evidence.source_row))
                })
                .expect("every fused row has at least one component")
        })
        .collect::<Vec<_>>();
    let mut fields = Vec::with_capacity(data_fields.len() + 6);
    let mut columns = Vec::with_capacity(data_fields.len() + 6);
    for field in data_fields {
        let vector_array = required_column(vector, field.name(), table, "vector projection")?;
        let full_text_array =
            required_column(full_text, field.name(), table, "full-text projection")?;
        if vector_array.data_type() != full_text_array.data_type() {
            return Err(LanceError::MetadataUnavailable {
                table: table.to_owned(),
                metadata: "hybrid projection",
                reason: format!(
                    "component schemas disagree for `{}`: {} versus {}",
                    field.name(),
                    vector_array.data_type(),
                    full_text_array.data_type()
                ),
            });
        }
        columns.push(
            interleave(
                &[vector_array.as_ref(), full_text_array.as_ref()],
                &interleave_indices,
            )
            .map_err(|source| LanceError::Arrow {
                operation: "interleave hybrid projection",
                source,
            })?,
        );
        fields.push(field.clone());
    }

    fields.push(Arc::new(Field::new(ROW_ID_COLUMN, DataType::UInt64, false)));
    columns.push(Arc::new(UInt64Array::from_iter_values(
        rows.iter().map(|row| row.row_id),
    )));
    fields.push(Arc::new(Field::new(
        VECTOR_RANK_COLUMN,
        DataType::UInt32,
        true,
    )));
    columns
        .push(Arc::new(UInt32Array::from_iter(rows.iter().map(|row| {
            row.vector.as_ref().map(|evidence| evidence.rank)
        }))));
    fields.push(Arc::new(Field::new(
        VECTOR_SCORE_COLUMN,
        DataType::Float32,
        true,
    )));
    columns
        .push(Arc::new(Float32Array::from_iter(rows.iter().map(|row| {
            row.vector.as_ref().and_then(|evidence| evidence.score)
        }))));
    fields.push(Arc::new(Field::new(
        FTS_RANK_COLUMN,
        DataType::UInt32,
        true,
    )));
    columns
        .push(Arc::new(UInt32Array::from_iter(rows.iter().map(|row| {
            row.full_text.as_ref().map(|evidence| evidence.rank)
        }))));
    fields.push(Arc::new(Field::new(
        FTS_SCORE_COLUMN,
        DataType::Float32,
        true,
    )));
    columns.push(Arc::new(Float32Array::from_iter(rows.iter().map(|row| {
        row.full_text.as_ref().and_then(|evidence| evidence.score)
    }))));
    fields.push(Arc::new(Field::new(
        RRF_SCORE_COLUMN,
        DataType::Float64,
        false,
    )));
    columns.push(Arc::new(Float64Array::from_iter_values(
        rows.iter().map(|row| row.relevance),
    )));

    RecordBatch::try_new(Arc::new(ArrowSchema::new(fields)), columns).map_err(|source| {
        LanceError::Arrow {
            operation: "build hybrid result",
            source,
        }
    })
}

pub(super) fn component_hits(
    batch: &RecordBatch,
    score_column: &str,
    table: &str,
    component: &'static str,
) -> Result<Vec<(u64, Option<f32>, usize)>> {
    let row_id_array = required_column(batch, ROW_ID_COLUMN, table, "hybrid row identity")?;
    let row_ids = row_id_array
        .as_any()
        .downcast_ref::<UInt64Array>()
        .ok_or_else(|| LanceError::MetadataUnavailable {
            table: table.to_owned(),
            metadata: "hybrid row identity",
            reason: format!("{component} `_rowid` is not UInt64"),
        })?;
    let score_array = required_column(batch, score_column, table, "hybrid component score")?;
    let scores = score_array
        .as_any()
        .downcast_ref::<Float32Array>()
        .ok_or_else(|| LanceError::MetadataUnavailable {
            table: table.to_owned(),
            metadata: "hybrid component score",
            reason: format!("{component} `{score_column}` is not Float32"),
        })?;
    let mut hits = Vec::with_capacity(batch.num_rows());
    for row in 0..batch.num_rows() {
        if row_ids.is_null(row) {
            return Err(LanceError::MetadataUnavailable {
                table: table.to_owned(),
                metadata: "hybrid row identity",
                reason: format!("{component} returned a null `_rowid`"),
            });
        }
        let score = if scores.is_null(row) {
            None
        } else {
            let score = scores.value(row);
            if !score.is_finite() {
                return Err(LanceError::MetadataUnavailable {
                    table: table.to_owned(),
                    metadata: "hybrid component score",
                    reason: format!("{component} returned a non-finite `{score_column}`"),
                });
            }
            Some(score)
        };
        hits.push((row_ids.value(row), score, row));
    }
    Ok(hits)
}

pub(super) fn ranking_list(
    channel: &str,
    hits: &[(u64, Option<f32>, usize)],
) -> sqlly_retrieval::RankingList {
    sqlly_retrieval::RankingList {
        channel: channel.to_owned(),
        ordered_ids: hits
            .iter()
            .map(|(row_id, _, _)| sqlly_retrieval::RecordId::from(format!("{row_id:020}")))
            .collect(),
    }
}

pub(super) fn add_component_evidence(
    rows: &mut HashMap<u64, FusedRow>,
    hits: Vec<(u64, Option<f32>, usize)>,
    table: &str,
    component: &'static str,
    evidence: impl Fn(&mut FusedRow) -> &mut Option<ComponentEvidence>,
) -> Result<()> {
    for (index, (row_id, score, source_row)) in hits.into_iter().enumerate() {
        let rank = u32::try_from(index + 1).map_err(|_| LanceError::MetadataUnavailable {
            table: table.to_owned(),
            metadata: "hybrid component rank",
            reason: format!("{component} rank exceeds UInt32"),
        })?;
        let row = rows.entry(row_id).or_insert_with(|| FusedRow::new(row_id));
        let evidence = evidence(row);
        if evidence.is_some() {
            return Err(LanceError::MetadataUnavailable {
                table: table.to_owned(),
                metadata: "hybrid row identity",
                reason: format!("{component} returned duplicate `_rowid` {row_id}"),
            });
        }
        *evidence = Some(ComponentEvidence {
            rank,
            score,
            source_row,
        });
    }
    Ok(())
}

pub(super) fn required_column(
    batch: &RecordBatch,
    name: &str,
    table: &str,
    metadata: &'static str,
) -> Result<ArrayRef> {
    batch
        .column_by_name(name)
        .cloned()
        .ok_or_else(|| LanceError::MetadataUnavailable {
            table: table.to_owned(),
            metadata,
            reason: format!("the engine result does not contain `{name}`"),
        })
}

fn min_max(values: &[f32]) -> Option<(f64, f64)> {
    let mut iter = values.iter().copied().map(f64::from);
    let first = iter.next()?;
    let (min, max) = iter.fold((first, first), |(lo, hi), v| (lo.min(v), hi.max(v)));
    Some((min, max))
}

fn normalize_distance_to_similarity(distance: f32, range: Option<(f64, f64)>) -> f64 {
    let Some((min, max)) = range else {
        return 0.0;
    };
    let span = max - min;
    if span <= f64::EPSILON {
        1.0
    } else {
        (1.0 - (f64::from(distance) - min) / span).clamp(0.0, 1.0)
    }
}

fn normalize_score(score: f32, range: Option<(f64, f64)>) -> f64 {
    let Some((min, max)) = range else {
        return 0.0;
    };
    let span = max - min;
    if span <= f64::EPSILON {
        1.0
    } else {
        ((f64::from(score) - min) / span).clamp(0.0, 1.0)
    }
}

pub(super) async fn apply_reranker(
    fused: RecordBatch,
    text_column: &str,
    query: &str,
    reranker: &dyn Reranker,
    top_n: Option<usize>,
    cancellation: &CancellationToken,
) -> Result<RecordBatch> {
    let num_rows = fused.num_rows();
    if num_rows == 0 {
        return Ok(fused);
    }
    let texts = extract_text_values(&fused, text_column)?;
    let documents = texts
        .into_iter()
        .enumerate()
        .map(|(index, text)| RerankDocument { index, text })
        .collect::<Vec<_>>();
    let mut scored = reranker
        .rerank(query, &documents, top_n, cancellation)
        .await?;
    scored.retain(|item| item.index < num_rows && item.relevance_score.is_finite());
    scored.sort_by(|a, b| {
        b.relevance_score
            .total_cmp(&a.relevance_score)
            .then_with(|| a.index.cmp(&b.index))
    });
    if let Some(limit) = top_n {
        scored.truncate(limit);
    }

    let indices = UInt32Array::from_iter_values(scored.iter().map(|s| s.index as u32));
    let schema = fused.schema();
    let mut columns = Vec::with_capacity(schema.fields().len());
    for (col_idx, field) in schema.fields().iter().enumerate() {
        if field.name() == RRF_SCORE_COLUMN {
            columns.push(Arc::new(Float64Array::from_iter_values(
                scored.iter().map(|s| s.relevance_score),
            )) as ArrayRef);
        } else {
            let taken = arrow::compute::take(fused.column(col_idx).as_ref(), &indices, None)
                .map_err(|source| LanceError::Arrow {
                    operation: "reorder reranked hybrid results",
                    source,
                })?;
            columns.push(taken);
        }
    }
    RecordBatch::try_new(schema, columns).map_err(|source| LanceError::Arrow {
        operation: "build reranked hybrid result",
        source,
    })
}

fn extract_text_values(batch: &RecordBatch, text_column: &str) -> Result<Vec<String>> {
    let Some(col) = batch.column_by_name(text_column) else {
        return Ok(vec![String::new(); batch.num_rows()]);
    };
    let mut out = Vec::with_capacity(batch.num_rows());
    match col.data_type() {
        DataType::Utf8 => {
            let arr = col
                .as_any()
                .downcast_ref::<arrow_array::StringArray>()
                .ok_or_else(|| {
                    LanceError::invalid_input("text_column", "expected Utf8 string column")
                })?;
            for row in 0..batch.num_rows() {
                if arr.is_null(row) {
                    out.push(String::new());
                } else {
                    out.push(arr.value(row).to_owned());
                }
            }
        }
        DataType::LargeUtf8 => {
            let arr = col
                .as_any()
                .downcast_ref::<arrow_array::LargeStringArray>()
                .ok_or_else(|| {
                    LanceError::invalid_input("text_column", "expected LargeUtf8 string column")
                })?;
            for row in 0..batch.num_rows() {
                if arr.is_null(row) {
                    out.push(String::new());
                } else {
                    out.push(arr.value(row).to_owned());
                }
            }
        }
        _ => {
            for _ in 0..batch.num_rows() {
                out.push(String::new());
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::StringArray;

    fn make_vector_batch(rows: &[(u64, &str, f32)]) -> RecordBatch {
        let schema = Arc::new(ArrowSchema::new(vec![
            Field::new(ROW_ID_COLUMN, DataType::UInt64, false),
            Field::new("title", DataType::Utf8, false),
            Field::new("_distance", DataType::Float32, true),
        ]));
        RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt64Array::from_iter_values(rows.iter().map(|r| r.0))),
                Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.1))),
                Arc::new(Float32Array::from_iter_values(rows.iter().map(|r| r.2))),
            ],
        )
        .expect("valid vector batch")
    }

    fn make_fts_batch(rows: &[(u64, &str, f32)]) -> RecordBatch {
        let schema = Arc::new(ArrowSchema::new(vec![
            Field::new(ROW_ID_COLUMN, DataType::UInt64, false),
            Field::new("title", DataType::Utf8, false),
            Field::new(NATIVE_FTS_SCORE_COLUMN, DataType::Float32, true),
        ]));
        RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt64Array::from_iter_values(rows.iter().map(|r| r.0))),
                Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.1))),
                Arc::new(Float32Array::from_iter_values(rows.iter().map(|r| r.2))),
            ],
        )
        .expect("valid fts batch")
    }

    fn data_fields() -> Vec<FieldRef> {
        vec![Arc::new(Field::new("title", DataType::Utf8, false))]
    }

    fn extract_ids_and_scores(batch: &RecordBatch) -> Vec<(u64, f64)> {
        let ids = batch
            .column_by_name(ROW_ID_COLUMN)
            .unwrap()
            .as_any()
            .downcast_ref::<UInt64Array>()
            .unwrap();
        let scores = batch
            .column_by_name(RRF_SCORE_COLUMN)
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        (0..batch.num_rows())
            .map(|i| (ids.value(i), scores.value(i)))
            .collect()
    }

    #[test]
    fn fusion_rrf_default_and_fractional_k() {
        let vec_batch = make_vector_batch(&[(1, "a", 0.1), (2, "b", 0.5)]);
        let fts_batch = make_fts_batch(&[(2, "b", 9.0), (3, "c", 3.0)]);

        let default_fused = fuse_hybrid(
            &vec_batch,
            &fts_batch,
            &data_fields(),
            10,
            HybridFusionStrategy::default(),
            "docs",
        )
        .unwrap();
        let got = extract_ids_and_scores(&default_fused);
        assert_eq!(got.len(), 3);
        // Row 2 appears in both lists (rank 2 in vec, rank 1 in fts) -> highest RRF score.
        assert_eq!(got[0].0, 2);
        let expected_row2 = 1.0 / 62.0 + 1.0 / 61.0;
        assert!((got[0].1 - expected_row2).abs() < 1e-12);
        // Row 1 (rank 1 in vec) beats Row 3 (rank 2 in fts).
        assert_eq!(got[1].0, 1);
        assert_eq!(got[2].0, 3);

        // Fractional k uses the f64 path and preserves ordering.
        let frac_fused = fuse_hybrid(
            &vec_batch,
            &fts_batch,
            &data_fields(),
            2,
            HybridFusionStrategy::Rrf { k: 10.5 },
            "docs",
        )
        .unwrap();
        let frac_got = extract_ids_and_scores(&frac_fused);
        assert_eq!(frac_got.len(), 2);
        assert_eq!(frac_got[0].0, 2);
        assert!((frac_got[0].1 - (1.0 / 12.5 + 1.0 / 11.5)).abs() < 1e-12);
    }

    #[test]
    fn fusion_linear_pure_vector_weight_one() {
        let vec_batch =
            make_vector_batch(&[(10, "close", 0.1), (20, "mid", 0.5), (30, "far", 0.9)]);
        let fts_batch = make_fts_batch(&[(30, "far", 10.0), (40, "fts-only", 8.0)]);

        let fused = fuse_hybrid(
            &vec_batch,
            &fts_batch,
            &data_fields(),
            10,
            HybridFusionStrategy::Linear { vector_weight: 1.0 },
            "docs",
        )
        .unwrap();
        let got = extract_ids_and_scores(&fused);
        assert_eq!(got.len(), 4);
        // Row 10 has min distance (0.1) -> sim 1.0; Row 20 has mid distance (0.5) -> sim 0.5.
        assert_eq!(got[0].0, 10);
        assert!((got[0].1 - 1.0).abs() < 1e-12);
        assert_eq!(got[1].0, 20);
        assert!((got[1].1 - 0.5).abs() < 1e-6);
        // Row 30 (max distance -> vec_sim 0.0) and Row 40 (fts-only -> vec_sim 0.0) tie at 0.0,
        // broken by ascending _rowid.
        assert_eq!(got[2].0, 30);
        assert!((got[2].1 - 0.0).abs() < 1e-12);
        assert_eq!(got[3].0, 40);
        assert!((got[3].1 - 0.0).abs() < 1e-12);
    }

    #[test]
    fn fusion_linear_pure_fts_weight_zero() {
        let vec_batch = make_vector_batch(&[(10, "vec-best", 0.05), (20, "vec-mid", 0.5)]);
        let fts_batch = make_fts_batch(&[
            (30, "fts-best", 12.0),
            (20, "vec-mid", 6.0),
            (40, "fts-low", 2.0),
        ]);

        let fused = fuse_hybrid(
            &vec_batch,
            &fts_batch,
            &data_fields(),
            10,
            HybridFusionStrategy::Linear { vector_weight: 0.0 },
            "docs",
        )
        .unwrap();
        let got = extract_ids_and_scores(&fused);
        assert_eq!(got.len(), 4);
        // Row 30 has max FTS score (12.0) -> 1.0; Row 20 has (6-2)/(12-2) = 0.4.
        assert_eq!(got[0].0, 30);
        assert!((got[0].1 - 1.0).abs() < 1e-12);
        assert_eq!(got[1].0, 20);
        assert!((got[1].1 - 0.4).abs() < 1e-12);
        // Row 10 (vec-only -> fts_sim 0.0) and Row 40 (min FTS score -> fts_sim 0.0) tie at 0.0.
        assert_eq!(got[2].0, 10);
        assert_eq!(got[3].0, 40);
    }

    #[test]
    fn fusion_linear_balanced_weight_half() {
        let vec_batch =
            make_vector_batch(&[(1, "vec-only", 0.0), (2, "both", 0.5), (3, "far", 1.0)]);
        let fts_batch = make_fts_batch(&[(4, "fts-only", 10.0), (2, "both", 5.0), (3, "far", 0.0)]);

        let fused = fuse_hybrid(
            &vec_batch,
            &fts_batch,
            &data_fields(),
            10,
            HybridFusionStrategy::Linear { vector_weight: 0.5 },
            "docs",
        )
        .unwrap();
        let got = extract_ids_and_scores(&fused);
        // Row 1: 0.5*1.0 + 0.5*0.0 = 0.5
        // Row 2: 0.5*0.5 + 0.5*0.5 = 0.5
        // Row 4: 0.5*0.0 + 0.5*1.0 = 0.5
        // Row 3: 0.5*0.0 + 0.5*0.0 = 0.0
        // Tie between 1, 2, 4 broken by ascending _rowid.
        assert_eq!(
            got.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![1, 2, 4, 3]
        );
        assert!((got[0].1 - 0.5).abs() < 1e-12);
        assert!((got[1].1 - 0.5).abs() < 1e-12);
        assert!((got[2].1 - 0.5).abs() < 1e-12);
        assert!((got[3].1 - 0.0).abs() < 1e-12);
    }

    #[test]
    fn fusion_linear_single_list_items() {
        // Vector-only single item -> min == max -> normalized similarity 1.0.
        let vec_only = make_vector_batch(&[(7, "only-vec", 0.42)]);
        let empty_fts = make_fts_batch(&[]);
        let fused_vec = fuse_hybrid(
            &vec_only,
            &empty_fts,
            &data_fields(),
            5,
            HybridFusionStrategy::Linear { vector_weight: 0.7 },
            "docs",
        )
        .unwrap();
        let got_vec = extract_ids_and_scores(&fused_vec);
        assert_eq!(got_vec.len(), 1);
        assert_eq!(got_vec[0].0, 7);
        assert!((got_vec[0].1 - 0.7).abs() < 1e-6);

        // FTS-only single item -> min == max -> normalized score 1.0.
        let empty_vec = make_vector_batch(&[]);
        let fts_only = make_fts_batch(&[(9, "only-fts", 4.5)]);
        let fused_fts = fuse_hybrid(
            &empty_vec,
            &fts_only,
            &data_fields(),
            5,
            HybridFusionStrategy::Linear { vector_weight: 0.7 },
            "docs",
        )
        .unwrap();
        let got_fts = extract_ids_and_scores(&fused_fts);
        assert_eq!(got_fts.len(), 1);
        assert_eq!(got_fts[0].0, 9);
        assert!((got_fts[0].1 - 0.3).abs() < 1e-6);
    }

    #[test]
    fn fusion_empty_inputs_return_empty_batch() {
        let empty_vec = make_vector_batch(&[]);
        let empty_fts = make_fts_batch(&[]);

        for strategy in [
            HybridFusionStrategy::default(),
            HybridFusionStrategy::Linear { vector_weight: 0.5 },
        ] {
            let fused =
                fuse_hybrid(&empty_vec, &empty_fts, &data_fields(), 10, strategy, "docs").unwrap();
            assert_eq!(fused.num_rows(), 0);
            assert!(fused.column_by_name(ROW_ID_COLUMN).is_some());
            assert!(fused.column_by_name(RRF_SCORE_COLUMN).is_some());
        }
    }

    #[test]
    fn fusion_rejects_invalid_strategy_parameters() {
        let vec_batch = make_vector_batch(&[(1, "a", 0.1)]);
        let fts_batch = make_fts_batch(&[(1, "a", 1.0)]);

        for invalid in [
            HybridFusionStrategy::Linear {
                vector_weight: -0.1,
            },
            HybridFusionStrategy::Linear { vector_weight: 1.1 },
            HybridFusionStrategy::Linear {
                vector_weight: f32::NAN,
            },
            HybridFusionStrategy::Rrf { k: 0.0 },
            HybridFusionStrategy::Rrf { k: -5.0 },
            HybridFusionStrategy::Rrf { k: f32::INFINITY },
        ] {
            assert!(
                fuse_hybrid(&vec_batch, &fts_batch, &data_fields(), 5, invalid, "docs").is_err(),
                "expected invalid strategy {invalid:?} to fail"
            );
        }
    }
}
