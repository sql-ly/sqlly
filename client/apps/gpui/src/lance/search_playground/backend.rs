//! Full-text and hybrid playground searches through the retrieval adapter.
//! Results are bounded by top K (at most `MAX_SEARCH_RESULTS` rows).

use std::time::Instant;

use futures::StreamExt as _;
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
    })
}

pub async fn hybrid_rows(
    adapter: &LanceAdapter,
    request: HybridSearchRequest,
    cancellation: CancellationToken,
) -> BackendResult<PlaygroundRows> {
    let started = Instant::now();
    let limit = request.vector.k;
    let table = request.vector.table.clone();
    let result = adapter
        .search_hybrid(request, cancellation.clone())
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
        provenance: PlaygroundProvenance::Hybrid(Box::new(result.provenance)),
        elapsed_ms: started.elapsed().as_millis(),
    })
}
