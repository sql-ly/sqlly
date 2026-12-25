//! Lance ingestion and chunking lab (WOW-08) and the database-to-AI bridge
//! (WOW-11). Backend only: the GPUI lab and `sqlly-cli ingest` drive these
//! APIs. Pipeline: source -> normalize -> chunk -> embed -> validate -> write
//! Lance -> index -> evaluate, with per-chunk lineage, idempotent reruns,
//! checkpoint/resume and explicit approvals for writes and paid calls.
//! The configuration schema is documented in `docs/lance-ingestion-pipeline.md`.

#![cfg(not(target_arch = "wasm32"))]

pub mod bridge;
pub mod checkpoint;
pub mod chunking;
pub mod config;
pub mod demo_data;
pub mod embed;
pub mod export;
pub mod lineage;
pub mod pipeline;
pub mod run;
pub mod source;

pub use bridge::{
    DataMovement, JoinRequest, JoinedRetrieval, MetadataEntry, MetadataHit, SemanticMetadataIndex,
    join_with_operational,
};
pub use checkpoint::{
    DEFAULT_BATCH_FLUSH_ROWS, INGESTION_CHECKPOINT_SCHEMA_VERSION, IngestionCheckpoint,
    SourceCheckpoint,
};
pub use chunking::{
    Chunk, ChunkPreview, TruncationWarning, compare_strategies, estimate_tokens, normalize_text,
    preview_chunks,
};
pub use config::{
    ChunkingConfig, ConnectionRef, DEFAULT_PARQUET_BATCH_SIZE, DeletePolicy, EmbeddingConfig,
    FieldMapping, FileFormat, IndexStep, PipelineConfig, ProviderKind, SourceConfig, TargetConfig,
    TargetIsolation, TokenizerConfig,
};
pub use embed::{
    CostEstimate, FixtureEmbeddingProvider, ResolvedEmbedder, check_budget, estimate_cost,
    fixture_vector, resolve_embedder,
};
pub use export::{PipelineExport, export_pipeline};
pub use lineage::{DestinationState, ModelLineage, scan_destination};
pub use pipeline::{
    EvaluationContext, EvaluationHook, IncrementalSyncSummary, IngestionPipeline, RunOptions,
};
pub use run::{CheckpointStore, EvaluationOutcome, IngestionRun, RunCounts, RunStatus};
pub use source::{
    ColumnClassification, ReadOnlyEvidence, S3ParquetUri, SourceBatch, SourceEnvironment,
    SourceFileMeta, SourceSnapshot, SourceStreamEvent, SourceStreamInit, classify_columns,
    is_secret_like, read_source, stream_source,
};
pub use sqlly_lance::CancellationToken;

/// Appends every approved write from this process's ingestion runs to the
/// JSON Lines audit trail at `path` (the same trail the app's Lance panels
/// write), unless an adapter carries its own audit context.
pub fn install_write_audit_log(path: impl Into<std::path::PathBuf>) {
    sqlly_lance::mutation::audit::set_default_write_audit(std::sync::Arc::new(
        sqlly_lance::mutation::audit::JsonlAuditLog::new(path),
    ));
}

#[derive(Debug, thiserror::Error)]
pub enum IngestionError {
    #[error("invalid pipeline configuration: {0}")]
    InvalidConfig(String),
    #[error("not available: {0}")]
    Unavailable(String),
    #[error(
        "column `{0}` looks like it holds secrets; approve it by name in mapping.approved_secret_columns or redact it"
    )]
    SecretColumnNotApproved(String),
    #[error("approval required: {0}")]
    ApprovalRequired(String),
    #[error("budget exceeded: {0}")]
    BudgetExceeded(String),
    #[error("source error: {0}")]
    Source(String),
    #[error("embedding provider error: {0}")]
    Provider(String),
    #[error("validation failed: {0}")]
    Validation(String),
    #[error("destination error: {0}")]
    Destination(String),
    #[error("checkpoint error: {0}")]
    Checkpoint(String),
    #[error("ingestion cancelled")]
    Cancelled,
    #[error(transparent)]
    Lance(sqlly_lance::LanceError),
}

impl From<sqlly_lance::LanceError> for IngestionError {
    fn from(error: sqlly_lance::LanceError) -> Self {
        match error {
            sqlly_lance::LanceError::Cancelled => Self::Cancelled,
            other => Self::Lance(other),
        }
    }
}
