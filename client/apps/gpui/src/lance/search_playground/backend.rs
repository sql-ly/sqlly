//! Full-text and hybrid playground searches through the retrieval adapter.
//! Results are bounded by top K (at most `MAX_SEARCH_RESULTS` rows).

use std::time::Instant;

use futures::StreamExt as _;
use sqlly_ai::rerank::{
    RerankConfig, RerankDocument, RerankHit, apply_rerank_order, rerank_documents,
};
use sqlly_lance::search_modes::{
    FullTextSearchProvenance, FullTextSearchRequest, HybridSearchProvenance, HybridSearchRequest,
};
use sqlly_lance::{CancellationToken, LanceAdapter, LanceError, RecordBatch, SchemaRef};

use crate::lance::backend::{BackendError, BackendResult, TableRows};
use crate::lance::view_model::LanceErrorKind;

#[derive(Debug, Clone)]
pub enum PlaygroundProvenance {
    FullText(Box<FullTextSearchProvenance>),
    Hybrid(Box<HybridSearchProvenance>),
}

#[derive(Debug, Clone)]
pub struct PlaygroundRows {
    pub table: TableRows,
    pub provenance: PlaygroundProvenance,
    pub elapsed_ms: u128,
    pub reranker_model: Option<String>,
}

fn lance_error(error: LanceError) -> BackendError {
    let kind = match &error {
        LanceError::Cancelled => LanceErrorKind::Cancelled,
        LanceError::UnsupportedOperation { .. } | LanceError::MissingFullTextIndex { .. } => {
            LanceErrorKind::Unsupported
        }
        LanceError::MetadataUnavailable { .. } => LanceErrorKind::Unknown,
        _ => LanceErrorKind::Failed,
    };
    BackendError::new(kind, error.to_string())
}

/// Opens a read adapter on the profile's main branch, like the retrieval
/// workbench does.
pub async fn open_adapter(
    profile: &sqlly_core::ConnectionProfile,
    cancellation: &CancellationToken,
) -> BackendResult<LanceAdapter> {
    use crate::lance::management_backend::ManagementError;
    crate::lance::management_backend::open_read_adapter(profile, cancellation)
        .await
        .map_err(|error| {
            let kind = match error {
                ManagementError::Cancelled => LanceErrorKind::Cancelled,
                ManagementError::PermissionDenied(_)
                | ManagementError::Detected {
                    class: crate::lance::management_backend::DetectedClass::PermissionDenied,
                    ..
                } => LanceErrorKind::PermissionDenied,
                _ => LanceErrorKind::Failed,
            };
            BackendError::new(
                kind,
                crate::lance::management::management_error_message(&error),
            )
        })
}

fn resolved_version(run: &sqlly_lance::RunProvenance, table: &str) -> BackendResult<u64> {
    run.tables
        .iter()
        .find(|resolved| resolved.table == table)
        .or_else(|| run.tables.first())
        .map(|resolved| resolved.version)
        .ok_or_else(|| {
            BackendError::new(
                LanceErrorKind::Unknown,
                "the search did not report the dataset version it read",
            )
        })
}

async fn collect(
    schema: SchemaRef,
    mut stream: sqlly_lance::BatchStream,
    limit: usize,
    cancellation: &CancellationToken,
) -> BackendResult<(
    Vec<sqlly_core::ResultColumn>,
    Vec<Vec<sqlly_core::CellValue>>,
)> {
    let columns = schema
        .fields()
        .iter()
        .map(|field| sqlly_engines::lance::arrow::result_column(field))
        .collect::<Vec<_>>();
    let mut rows = Vec::new();
    while let Some(batch) = stream.next().await {
        if cancellation.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let batch: RecordBatch = batch.map_err(lance_error)?;
        for row in 0..batch.num_rows() {
            if rows.len() >= limit {
                return Ok((columns, rows));
            }
            rows.push(sqlly_engines::lance::arrow::row_values(&batch, row));
        }
    }
    Ok((columns, rows))
}

pub async fn full_text_rows(
    adapter: &LanceAdapter,
    request: FullTextSearchRequest,
    cancellation: CancellationToken,
) -> BackendResult<PlaygroundRows> {
    let started = Instant::now();
    let limit = request.k;
    let table = request.table.clone();
    let result = adapter
        .search_full_text(request, cancellation.clone())
        .await
        .map_err(lance_error)?;
    let version = resolved_version(&result.provenance.run, &table)?;
    let (columns, rows) = collect(result.schema, result.stream, limit, &cancellation).await?;
    Ok(PlaygroundRows {
        table: TableRows {
            columns,
            rows,
            resolved_version: version,
        },
        provenance: PlaygroundProvenance::FullText(Box::new(result.provenance)),
        elapsed_ms: started.elapsed().as_millis(),
        reranker_model: None,
    })
}

fn cell_as_text(cell: &sqlly_core::CellValue) -> String {
    match cell {
        sqlly_core::CellValue::String(s) => s.clone(),
        sqlly_core::CellValue::I64(v) => v.to_string(),
        sqlly_core::CellValue::F64(v) => v.to_string(),
        sqlly_core::CellValue::Bool(v) => v.to_string(),
        sqlly_core::CellValue::Null => String::new(),
        other => format!("{other:?}"),
    }
}

/// Extracts [`RerankDocument`]s from collected hybrid result rows using the
/// full-text column (and optional ID column for stable document IDs).
pub fn extract_rerank_documents(
    columns: &[sqlly_core::ResultColumn],
    rows: &[Vec<sqlly_core::CellValue>],
    text_column: &str,
    id_column: Option<&str>,
) -> Vec<RerankDocument> {
    let text_idx = columns.iter().position(|col| col.name == text_column);
    let id_idx = id_column.and_then(|name| columns.iter().position(|col| col.name == name));
    rows.iter()
        .enumerate()
        .map(|(row_index, row)| {
            let id = id_idx
                .and_then(|idx| row.get(idx))
                .map(cell_as_text)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| row_index.to_string());
            let text = text_idx
                .and_then(|idx| row.get(idx))
                .map(cell_as_text)
                .unwrap_or_else(|| {
                    row.iter()
                        .filter_map(|cell| match cell {
                            sqlly_core::CellValue::String(s) if !s.trim().is_empty() => {
                                Some(s.as_str())
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                });
            RerankDocument { id, text }
        })
        .collect()
}

/// Reorders `rows` according to cross-encoder `hits` and attaches `_rerank_score`.
pub fn apply_rerank_to_rows(
    columns: &mut Vec<sqlly_core::ResultColumn>,
    rows: Vec<Vec<sqlly_core::CellValue>>,
    hits: &[RerankHit],
) -> Vec<Vec<sqlly_core::CellValue>> {
    let score_col = match columns.iter().position(|col| col.name == "_rerank_score") {
        Some(idx) => idx,
        None => {
            columns.push(sqlly_core::ResultColumn {
                name: "_rerank_score".into(),
                data_type: "Float64".into(),
                nullable: false,
            });
            columns.len() - 1
        }
    };
    apply_rerank_order(rows, hits, |row, score| {
        if score_col < row.len() {
            row[score_col] = sqlly_core::CellValue::F64(score);
        } else {
            while row.len() < score_col {
                row.push(sqlly_core::CellValue::Null);
            }
            row.push(sqlly_core::CellValue::F64(score));
        }
    })
}

pub async fn hybrid_rows(
    adapter: &LanceAdapter,
    request: HybridSearchRequest,
    rerank: Option<(RerankConfig, Option<usize>)>,
    id_column: Option<String>,
    cancellation: CancellationToken,
) -> BackendResult<PlaygroundRows> {
    let started = Instant::now();
    let limit = request.vector.k;
    let table = request.vector.table.clone();
    let text_column = request.text_column.clone();
    let query = request.query.clone();
    let result = adapter
        .search_hybrid(request, cancellation.clone())
        .await
        .map_err(lance_error)?;
    let version = resolved_version(&result.provenance.run, &table)?;
    let (mut columns, mut rows) =
        collect(result.schema, result.stream, limit, &cancellation).await?;
    let mut provenance = result.provenance;
    let mut reranker_model = None;
    if let Some((config, top_n)) = rerank
        && !rows.is_empty()
    {
        if cancellation.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let documents =
            extract_rerank_documents(&columns, &rows, &text_column, id_column.as_deref());
        let keep = top_n.map_or(limit, |top_n| top_n.min(limit));
        let mut hits = rerank_documents(&config, &query, &documents, Some(keep))
            .await
            .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))?;
        // Best first already; local servers may ignore the requested count.
        hits.truncate(keep);
        rows = apply_rerank_to_rows(&mut columns, rows, &hits);
        provenance.fusion.reranked = true;
        reranker_model = Some(config.effective_model().to_owned());
    }
    Ok(PlaygroundRows {
        table: TableRows {
            columns,
            rows,
            resolved_version: version,
        },
        provenance: PlaygroundProvenance::Hybrid(Box::new(provenance)),
        elapsed_ms: started.elapsed().as_millis(),
        reranker_model,
    })
}
