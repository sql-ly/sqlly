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
    MaintenanceOperation,
};
pub use model::*;
pub use mutation::{
    ApprovalExpiry, ApprovedMutation, ColumnChange, CommitReceipt, DuplicateKeyPolicy,
    MergeMatched, MergeNotMatched, MergeOptions, MergePreviewCounts, MutationIntent, MutationKind,
    MutationOutcome, MutationPreview, MutationPreviewOptions, MutationSamples, MutationTarget,
    MutationWarning, NewColumn, NewColumnValue, NullKeyPolicy, Preview,
};
pub use overview::{
    DataSize, RowCount, SCHEMA_FINGERPRINT_PREFIX, TableOverview, schema_fingerprint,
};
pub use stream::BatchStream;
pub use tokio_util::sync::CancellationToken;
pub use transfer::*;
