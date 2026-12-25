#![forbid(unsafe_code)]

mod adapter;
pub mod ddl;
mod error;
mod explain;
mod hashing;
pub mod history;
pub mod index_estimate;
pub mod jobs;
pub mod media;
mod model;
pub mod mutation;
pub mod overview;
mod path;
pub mod remote;
pub mod search_modes;
mod sql;
mod stream;
pub mod transfer;

pub use adapter::LanceAdapter;
pub use adapter::validate_search as validate_search_request;
pub use arrow_array::RecordBatch;
pub use arrow_schema::{DataType, Field, FieldRef, Schema, SchemaRef};
pub use ddl::{
    ApprovedCatalogAction, CatalogIntent, CatalogPreview, CatalogReceipt, ColumnSpec,
    ColumnTypeSpec, IndexBuildSpec, SchemaExportFormat, build_arrow_schema, export_schema_code,
};
pub use error::{LanceError, Result};
pub use history::{
    BranchInfo, CleanupConfirmation, CleanupPlan, CleanupReceipt, CleanupRequest, CleanupRetention,
    DatasetRefs, DisposableCopy, ExperimentTarget, RefCheckout, RefSelector, TagInfo,
};
pub use index_estimate::{IndexBuildEstimate, IndexBuildEstimateRequest};
pub use jobs::{
    CancelSemantics, JobReceipt, JobStatus, JobTarget, MaintenanceJob, MaintenanceJobs,
    MaintenanceOperation, RawCompactionReceipt, RawIndexReceipt, RemoteCompactionStatus,
    RemoteIndexStatus, RemoteMaintenanceState, RemoteMaintenanceStatus,
};
pub use model::*;
pub use mutation::{
    ApprovalExpiry, ApprovedMutation, ColumnChange, CommitReceipt, DuplicateKeyPolicy,
    MergeMatched, MergeNotMatched, MergeOptions, MergePreviewCounts, MutationIntent, MutationKind,
    MutationOutcome, MutationPreview, MutationPreviewOptions, MutationSamples, MutationTarget,
    MutationWarning, NewColumn, NewColumnValue, NullKeyPolicy, Preview,
};
pub use overview::{
    ColumnStorageStat, DataSize, RowCount, SCHEMA_FINGERPRINT_PREFIX, StorageSummary,
    TableOverview, schema_fingerprint,
};
pub use search_modes::{
    FusionStrategy, HttpReranker, RerankDocument, RerankScore, Reranker, RerankerConfig,
    RerankerProvider,
};
pub use sql::referenced_tables;
pub use stream::BatchStream;
pub use tokio_util::sync::CancellationToken;
pub use transfer::*;

/// Convert Arrow `RecordBatch`es into JSON row objects using `arrow-json`.
pub fn batches_to_json_rows(batches: &[RecordBatch]) -> Result<Vec<serde_json::Value>> {
    if batches.is_empty() {
        return Ok(Vec::new());
    }
    let mut buf = Vec::new();
    {
        let mut writer = arrow_json::LineDelimitedWriter::new(&mut buf);
        for batch in batches {
            writer
                .write(batch)
                .map_err(LanceError::arrow("serialize record batch to JSON"))?;
        }
        writer
            .finish()
            .map_err(LanceError::arrow("finish JSON batch serialization"))?;
    }
    let text = String::from_utf8(buf).map_err(|e| LanceError::InvalidInput {
        parameter: "batches",
        reason: format!("JSON batch output was not valid UTF-8: {e}"),
    })?;
    let mut rows = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let val: serde_json::Value =
            serde_json::from_str(line).map_err(|e| LanceError::InvalidInput {
                parameter: "batches",
                reason: format!("failed to parse serialized JSON row: {e}"),
            })?;
        rows.push(val);
    }
    Ok(rows)
}
