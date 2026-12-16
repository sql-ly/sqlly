//! Reciprocal-rank fusion of the hybrid search's vector and full-text component lists,
//! keeping each component's rank and score as evidence.

use super::*;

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
    rank_constant: u32,
    table: &str,
) -> Result<RecordBatch> {
    let vector_hits = component_hits(vector, "_distance", table, "vector")?;
    let full_text_hits = component_hits(full_text, NATIVE_FTS_SCORE_COLUMN, table, "full-text")?;
    // Scores and order come from the shared sqlly-retrieval RRF. Row IDs are
    // zero-padded so its record-ID tie-break matches numeric `_rowid` order.
    let rankings = [
        ranking_list("vector", &vector_hits),
        ranking_list("full-text", &full_text_hits),
    ];
    let mut rows =
        HashMap::<u64, FusedRow>::with_capacity(vector_hits.len() + full_text_hits.len());
    add_component_evidence(&mut rows, vector_hits, table, "vector", |row| {
        &mut row.vector
    })?;
    add_component_evidence(&mut rows, full_text_hits, table, "full-text", |row| {
        &mut row.full_text
    })?;
    let fused =
        sqlly_retrieval::reciprocal_rank_fusion(&rankings, rank_constant).map_err(|error| {
            LanceError::MetadataUnavailable {
                table: table.to_owned(),
                metadata: "hybrid fusion",
                reason: error.to_string(),
            }
        })?;
    let rows = fused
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
        .collect::<Vec<_>>();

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
