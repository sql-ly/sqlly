//! Database-to-AI bridge (WOW-11): semantic search over schema descriptions
//! with local embeddings, and a local join of retrieval hits with approved
//! fields of current operational rows. The join runs in an in-memory
//! DataFusion context that is never persisted, and every result carries a
//! data-movement record: what was read, from where, and when.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;

use arrow_array::{Array, ArrayRef, BooleanArray, RecordBatch, StringArray, UInt64Array};
use chrono::{DateTime, Utc};
use datafusion::datasource::MemTable;
use datafusion::prelude::SessionContext;
use serde::{Deserialize, Serialize};
use sqlly_core::ConnectionProfile;
use sqlly_lance::{CancellationToken, DataType, Field, Schema};

use super::IngestionError;
use super::config::{ConnectionRef, EmbeddingConfig};
use super::embed::{EmbedStats, ResolvedEmbedder, embed_texts};
use super::source::{
    ReadOnlyEvidence, cell_to_json, is_secret_like, read_only_evidence, read_only_profile,
};
use crate::query::{QueryEvent, QueryExecutor};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataEntry {
    pub table: String,
    /// `None` describes the table itself.
    pub column: Option<String>,
    pub data_type: Option<String>,
    pub description: String,
}

impl MetadataEntry {
    fn embedding_text(&self) -> String {
        let name = match &self.column {
            Some(column) => format!("{}.{column}", self.table),
            None => self.table.clone(),
        };
        let words = name.replace(['_', '.'], " ");
        format!("{words}: {}", self.description)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetadataHit {
    pub entry: MetadataEntry,
    /// Cosine similarity between local embeddings; a ranking signal, not a
    /// calibrated relevance score.
    pub score: f32,
    pub secret_like: bool,
    pub approved: bool,
}

/// In-memory index of schema descriptions embedded with a local provider.
pub struct SemanticMetadataIndex {
    entries: Vec<MetadataEntry>,
    vectors: Vec<Vec<f32>>,
    approved_secret_columns: BTreeSet<String>,
    embedder: ResolvedEmbedder,
    config: EmbeddingConfig,
}

impl SemanticMetadataIndex {
    pub async fn build(
        entries: Vec<MetadataEntry>,
        embedder: ResolvedEmbedder,
        config: EmbeddingConfig,
        approved_secret_columns: impl IntoIterator<Item = String>,
        cancel: &CancellationToken,
    ) -> Result<Self, IngestionError> {
        let texts = entries.iter().map(MetadataEntry::embedding_text).collect();
        let vectors =
            embed_texts(&embedder, &config, texts, &EmbedStats::default(), cancel).await?;
        Ok(Self {
            entries,
            vectors,
            approved_secret_columns: approved_secret_columns.into_iter().collect(),
            embedder,
            config,
        })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub async fn search(
        &self,
        query: &str,
        k: usize,
        cancel: &CancellationToken,
    ) -> Result<Vec<MetadataHit>, IngestionError> {
        if k == 0 || self.entries.is_empty() {
            return Ok(Vec::new());
        }
        let query_vector = embed_texts(
            &self.embedder,
            &self.config,
            vec![query.to_owned()],
            &EmbedStats::default(),
            cancel,
        )
        .await?
        .pop()
        .unwrap_or_default();
        let query_norm = query_vector.iter().map(|x| x * x).sum::<f32>().sqrt();
        let mut scored: Vec<(usize, f32)> = self
            .vectors
            .iter()
            .enumerate()
            .map(|(index, vector)| {
                (
                    index,
                    cosine_with_query_norm(&query_vector, query_norm, vector),
                )
            })
            .collect();
        let cmp = |a: &(usize, f32), b: &(usize, f32)| b.1.total_cmp(&a.1);
        if scored.len() > k {
            scored.select_nth_unstable_by(k - 1, cmp);
            scored.truncate(k);
        }
        scored.sort_by(cmp);
        let hits = scored
            .into_iter()
            .map(|(index, score)| {
                let entry = &self.entries[index];
                let secret_like = entry.column.as_deref().is_some_and(is_secret_like);
                MetadataHit {
                    entry: entry.clone(),
                    score,
                    secret_like,
                    approved: !secret_like
                        || entry
                            .column
                            .as_ref()
                            .is_some_and(|c| self.approved_secret_columns.contains(c)),
                }
            })
            .collect();
        Ok(hits)
    }
}

fn cosine_with_query_norm(query: &[f32], query_norm: f32, candidate: &[f32]) -> f32 {
    if query_norm == 0.0 || query.len() != candidate.len() {
        return 0.0;
    }
    let mut dot = 0.0_f32;
    let mut cand_sq = 0.0_f32;
    for (&x, &y) in query.iter().zip(candidate) {
        dot += x * y;
        cand_sq += y * y;
    }
    let cand_norm = cand_sq.sqrt();
    if cand_norm == 0.0 {
        0.0
    } else {
        dot / (query_norm * cand_norm)
    }
}

pub struct JoinRequest<'a> {
    /// Retrieval results; must hold `hit_id_column` as Utf8.
    pub hits: RecordBatch,
    pub hit_id_column: String,
    pub connection: ConnectionRef,
    pub saved_profile: Option<ConnectionProfile>,
    pub base_dir: &'a Path,
    /// Read-only query returning current operational rows.
    pub query: String,
    pub id_column: String,
    /// The only operational fields that leave the database.
    pub approved_fields: Vec<String>,
    pub approved_secret_columns: Vec<String>,
    pub max_rows_read: usize,
    /// Identity of the connection the Lance dataset was ingested from
    /// (`IngestionRun.source.identity`). A different connection needs approval.
    pub dataset_source_identity: Option<String>,
    pub approve_cross_connection: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DataMovement {
    pub source_identity: String,
    /// Client clock when the operational read started; not a database
    /// snapshot-isolation guarantee.
    pub source_snapshot_time: DateTime<Utc>,
    pub rows_read: u64,
    pub rows_retained: u64,
    pub fields_read: Vec<String>,
    pub hits: u64,
    pub hits_matched: u64,
    pub read_only: ReadOnlyEvidence,
    pub destination: String,
    pub truncated: bool,
}

pub struct JoinedRetrieval {
    pub batches: Vec<RecordBatch>,
    pub movement: DataMovement,
}

pub const OPERATIONAL_PREFIX: &str = "op_";

/// Join hits with approved operational fields by business id. Operational
/// values travel as text so no type is guessed; columns come back prefixed
/// `op_`. Output order follows hit rank.
pub async fn join_with_operational(
    queries: &dyn QueryExecutor,
    request: JoinRequest<'_>,
    cancel: &CancellationToken,
) -> Result<JoinedRetrieval, IngestionError> {
    let identity = request.connection.identity(request.base_dir);
    if let Some(dataset) = &request.dataset_source_identity
        && *dataset != identity
        && !request.approve_cross_connection
    {
        return Err(IngestionError::ApprovalRequired(format!(
            "the dataset came from {dataset} but the join reads {identity}; approve the cross-connection join explicitly"
        )));
    }
    for field in &request.approved_fields {
        if is_secret_like(field) && !request.approved_secret_columns.contains(field) {
            return Err(IngestionError::SecretColumnNotApproved(field.clone()));
        }
    }
    let hit_ids: HashSet<String> = {
        let ids = super::lineage::string_column(&request.hits, &request.hit_id_column)?;
        (0..ids.len())
            .filter(|&row| !ids.is_null(row))
            .map(|row| ids.value(row).to_owned())
            .collect()
    };
    let profile = read_only_profile(
        &request.connection,
        request.base_dir,
        request.saved_profile.as_ref(),
    )?;
    let snapshot_time = Utc::now();
    let mut handle = queries
        .execute_full_values(&profile, None, &request.query, 256)
        .await
        .map_err(|error| IngestionError::Source(error.to_string()))?;
    let mut picks: Vec<usize> = Vec::new();
    let mut id_index = None;
    let mut retained: Vec<Vec<Option<String>>> = Vec::new();
    let mut rows_read = 0u64;
    let mut truncated = false;
    loop {
        let event = handle.events.recv().await.unwrap_or(QueryEvent::Cancelled);
        if cancel.is_cancelled() {
            let _ = queries.cancel(&handle.task_id).await;
            return Err(IngestionError::Cancelled);
        }
        match event {
            QueryEvent::ResultSet {
                index: 0,
                columns: set,
            } => {
                let columns: Vec<String> = set.into_iter().map(|c| c.name).collect();
                id_index = columns.iter().position(|c| *c == request.id_column);
                picks = request
                    .approved_fields
                    .iter()
                    .map(|field| {
                        columns.iter().position(|c| c == field).ok_or_else(|| {
                            IngestionError::Source(format!(
                                "approved field `{field}` is not in the query result"
                            ))
                        })
                    })
                    .collect::<Result<_, _>>()?;
            }
            QueryEvent::Rows { index: 0, rows } if !truncated => {
                let id_index = id_index.ok_or_else(|| {
                    IngestionError::Source(format!(
                        "id column `{}` is not in the query result",
                        request.id_column
                    ))
                })?;
                for row in rows {
                    rows_read += 1;
                    if rows_read as usize > request.max_rows_read {
                        truncated = true;
                        let _ = queries.cancel(&handle.task_id).await;
                        break;
                    }
                    let id = row.get(id_index).and_then(text);
                    if id.as_ref().is_some_and(|id| hit_ids.contains(id)) {
                        let mut values = Vec::with_capacity(1 + picks.len());
                        values.push(id);
                        values.extend(picks.iter().map(|&i| row.get(i).and_then(text)));
                        retained.push(values);
                    }
                }
            }
            QueryEvent::Error { message } => return Err(IngestionError::Source(message)),
            QueryEvent::Completed { .. } => break,
            QueryEvent::Cancelled => {
                // This read ends itself at the row limit.
                if truncated {
                    break;
                }
                return Err(IngestionError::Source(
                    crate::query::STOPPED_EARLY.to_string(),
                ));
            }
            _ => {}
        }
    }
    let rows_retained = retained.len() as u64;
    let operational = operational_batch(&request.approved_fields, retained)?;
    let hits = with_rank(&request.hits)?;
    let context = SessionContext::new();
    let register = |name: &str, batch: RecordBatch| -> Result<(), IngestionError> {
        let table = MemTable::try_new(batch.schema(), vec![vec![batch]]).map_err(df_error)?;
        context
            .register_table(name, Arc::new(table))
            .map_err(df_error)?;
        Ok(())
    };
    register("hits", hits)?;
    register("operational", operational)?;
    let hit_columns: Vec<String> = request
        .hits
        .schema()
        .fields()
        .iter()
        .map(|field| format!("h.{}", quote_ident(field.name())))
        .collect();
    let op_columns: Vec<String> = request
        .approved_fields
        .iter()
        .map(|field| {
            format!(
                "o.{} AS {}",
                quote_ident(field),
                quote_ident(&format!("{OPERATIONAL_PREFIX}{field}"))
            )
        })
        .collect();
    let select_ops = if op_columns.is_empty() {
        String::new()
    } else {
        format!(", {}", op_columns.join(", "))
    };
    let sql = format!(
        "SELECT {hits_sel}{select_ops}, (o.\"__sqlly_business_id\" IS NOT NULL) AS \"__sqlly_op_matched\" FROM hits h LEFT JOIN operational o ON h.{id} = o.\"__sqlly_business_id\" ORDER BY h.\"__sqlly_hit_rank\"",
        hits_sel = hit_columns.join(", "),
        id = quote_ident(&request.hit_id_column),
    );
    let raw_batches = context
        .sql(&sql)
        .await
        .map_err(df_error)?
        .collect()
        .await
        .map_err(df_error)?;
    let (batches, hits_matched) = count_and_strip_matched(raw_batches)?;
    Ok(JoinedRetrieval {
        batches,
        movement: DataMovement {
            source_identity: identity,
            source_snapshot_time: snapshot_time,
            rows_read: rows_read.min(request.max_rows_read as u64),
            rows_retained,
            fields_read: std::iter::once(request.id_column.clone())
                .chain(request.approved_fields.iter().cloned())
                .collect(),
            hits: hit_ids.len() as u64,
            hits_matched,
            read_only: read_only_evidence(profile.database_type),
            destination: "in-memory local join; nothing is written".into(),
            truncated,
        },
    })
}

/// Counts rows where the join key (`o."__sqlly_business_id" IS NOT NULL`)
/// matched, and strips the internal helper column from the returned batches.
fn count_and_strip_matched(
    raw_batches: Vec<RecordBatch>,
) -> Result<(Vec<RecordBatch>, u64), IngestionError> {
    let mut matched = 0u64;
    let mut cleaned = Vec::with_capacity(raw_batches.len());
    for batch in raw_batches {
        let idx = batch
            .schema()
            .index_of("__sqlly_op_matched")
            .map_err(|_| IngestionError::Validation("join output lacks match marker".into()))?;
        let flags = batch
            .column(idx)
            .as_any()
            .downcast_ref::<BooleanArray>()
            .ok_or_else(|| IngestionError::Validation("match marker is not Boolean".into()))?;
        for row in 0..flags.len() {
            if !flags.is_null(row) && flags.value(row) {
                matched += 1;
            }
        }
        let keep_indices: Vec<usize> = (0..batch.num_columns()).filter(|&i| i != idx).collect();
        let projected = batch
            .project(&keep_indices)
            .map_err(|error| IngestionError::Validation(error.to_string()))?;
        cleaned.push(projected);
    }
    Ok((cleaned, matched))
}

fn text(cell: &sqlly_core::CellValue) -> Option<String> {
    match cell_to_json(cell) {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => Some(s),
        other => Some(other.to_string()),
    }
}

fn operational_batch(
    fields: &[String],
    rows: Vec<Vec<Option<String>>>,
) -> Result<RecordBatch, IngestionError> {
    let mut schema_fields = vec![Field::new("__sqlly_business_id", DataType::Utf8, true)];
    schema_fields.extend(fields.iter().map(|f| Field::new(f, DataType::Utf8, true)));
    let width = schema_fields.len();
    let columns: Vec<ArrayRef> = (0..width)
        .map(|index| {
            Arc::new(StringArray::from_iter(
                rows.iter().map(|row| row[index].as_deref()),
            )) as ArrayRef
        })
        .collect();
    RecordBatch::try_new(Arc::new(Schema::new(schema_fields)), columns)
        .map_err(|error| IngestionError::Validation(error.to_string()))
}

fn with_rank(hits: &RecordBatch) -> Result<RecordBatch, IngestionError> {
    let mut fields: Vec<Field> = hits
        .schema()
        .fields()
        .iter()
        .map(|f| f.as_ref().clone())
        .collect();
    fields.push(Field::new("__sqlly_hit_rank", DataType::UInt64, false));
    let mut columns = hits.columns().to_vec();
    columns.push(Arc::new(UInt64Array::from_iter_values(
        0..hits.num_rows() as u64,
    )));
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)
        .map_err(|error| IngestionError::Validation(error.to_string()))
}

fn quote_ident(name: &str) -> String {
    crate::lance_util::sql_quote_ident(name)
}

fn df_error(error: datafusion::error::DataFusionError) -> IngestionError {
    IngestionError::Validation(format!("local join failed: {error}"))
}
