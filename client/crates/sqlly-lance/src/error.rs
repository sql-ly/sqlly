use std::path::PathBuf;

use crate::BackendKind;

pub type Result<T> = std::result::Result<T, LanceError>;

#[derive(Debug, thiserror::Error)]
pub enum LanceError {
    #[error("invalid local path `{path}`: {reason}")]
    InvalidPath { path: PathBuf, reason: String },

    #[error("I/O failed while attempting to {operation} `{path}`")]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("operation was cancelled")]
    Cancelled,

    #[error("invalid value for `{parameter}`: {reason}")]
    InvalidInput {
        parameter: &'static str,
        reason: String,
    },

    #[error("unsupported operation `{operation}`: {reason}")]
    UnsupportedOperation {
        operation: &'static str,
        reason: String,
    },

    /// A read the connection's capabilities deny for this principal (as opposed to
    /// [`LanceError::MutationPermissionDenied`], which is the write opt-in gate).
    #[error("permission denied for `{operation}`: {reason}")]
    PermissionDenied {
        operation: &'static str,
        reason: String,
    },

    /// The service runs this operation itself; the client must not.
    #[error("`{operation}` is managed by the server on this connection: {reason}")]
    ServerManaged {
        operation: &'static str,
        reason: String,
    },

    #[error("unknown table `{table}` on {backend}")]
    UnknownTable { backend: BackendKind, table: String },

    #[error("unknown column `{column}` on table `{table}`")]
    UnknownColumn { table: String, column: String },

    #[error(
        "full-text search requires an inverted index on `{column}` in table `{table}` at version {version}"
    )]
    MissingFullTextIndex {
        table: String,
        column: String,
        version: u64,
    },

    #[error("SQL rejected: {reason}")]
    UnsafeSql { reason: String },

    #[error("metadata `{metadata}` is unavailable for table `{table}`: {reason}")]
    MetadataUnavailable {
        table: String,
        metadata: &'static str,
        reason: String,
    },

    #[error("query vector component at index {index} is not finite")]
    NonFiniteVector { index: usize },

    #[error("query vector for `{column}` has dimension {actual}; expected {expected}")]
    VectorDimension {
        column: String,
        expected: usize,
        actual: usize,
    },

    #[error(
        "mutation permission denied while attempting to {operation}; open the adapter through the explicit writable path with the profile write opt-in"
    )]
    MutationPermissionDenied { operation: &'static str },

    #[error("mutation approval is invalid: {reason}")]
    InvalidApproval { reason: String },

    #[error("mutation approval expired at {expires_at}")]
    ApprovalExpired {
        expires_at: chrono::DateTime<chrono::Utc>,
    },

    #[error(
        "dataset head changed from expected version {expected} to {actual}; preview the mutation again"
    )]
    StaleHead { expected: u64, actual: u64 },

    #[error("mutation predicate matched {actual} rows; expected exactly {expected}")]
    ExpectedRowCount { expected: u64, actual: u64 },

    #[error("non-finite vector value in column `{column}` at row {row}")]
    NonFiniteDataVector { column: String, row: usize },

    #[error(
        "mutation {operation_hash} may have committed from version {old_version} to {new_version:?}; its outcome is unknown and it will not be retried: {reason}"
    )]
    MutationOutcomeUnknown {
        operation_hash: String,
        old_version: u64,
        new_version: Option<u64>,
        reason: String,
    },

    /// A cloud or managed LanceDB failure. `message` is the SDK error chain
    /// with credentials, signed-URL tokens and auth headers removed; the raw
    /// source is deliberately not kept so it cannot leak through `source()`.
    #[error("{operation} failed ({failure}): {message}")]
    Remote {
        operation: &'static str,
        failure: crate::remote::RemoteFailure,
        message: String,
    },

    /// A table's dataset could not be opened; `reason` is the SDK's error
    /// chain, so the message says where and why rather than only what.
    #[error("could not open the table dataset at `{path}`: {reason}")]
    OpenTable { path: String, reason: String },

    #[error("Lance failed while attempting to {operation}")]
    Lance {
        operation: &'static str,
        #[source]
        source: lance::Error,
    },

    #[error("LanceDB failed while attempting to {operation}")]
    LanceDb {
        operation: &'static str,
        #[source]
        source: lancedb::Error,
    },

    #[error("DataFusion failed while attempting to {operation}")]
    DataFusion {
        operation: &'static str,
        #[source]
        source: datafusion::error::DataFusionError,
    },

    #[error("Arrow failed while attempting to {operation}")]
    Arrow {
        operation: &'static str,
        #[source]
        source: arrow::error::ArrowError,
    },

    #[error("JSON metadata decoding failed while attempting to {operation}")]
    Json {
        operation: &'static str,
        #[source]
        source: serde_json::Error,
    },

    #[error("Parquet failed while attempting to {operation}")]
    Parquet {
        operation: &'static str,
        #[source]
        source: parquet::errors::ParquetError,
    },
}

impl LanceError {
    pub(crate) fn invalid_input(parameter: &'static str, reason: impl Into<String>) -> Self {
        Self::InvalidInput {
            parameter,
            reason: reason.into(),
        }
    }

    pub(crate) fn unsupported(operation: &'static str, reason: impl Into<String>) -> Self {
        Self::UnsupportedOperation {
            operation,
            reason: reason.into(),
        }
    }

    pub(crate) fn unsafe_sql(reason: impl Into<String>) -> Self {
        Self::UnsafeSql {
            reason: reason.into(),
        }
    }

    pub(crate) fn lance(operation: &'static str) -> impl FnMut(lance::Error) -> Self {
        move |source| Self::Lance { operation, source }
    }

    pub(crate) fn lancedb(operation: &'static str) -> impl FnMut(lancedb::Error) -> Self {
        move |source| Self::LanceDb { operation, source }
    }

    pub(crate) fn datafusion(
        operation: &'static str,
    ) -> impl FnMut(datafusion::error::DataFusionError) -> Self {
        move |source| Self::DataFusion { operation, source }
    }

    pub(crate) fn arrow(operation: &'static str) -> impl FnMut(arrow::error::ArrowError) -> Self {
        move |source| Self::Arrow { operation, source }
    }

    pub(crate) fn parquet(
        operation: &'static str,
    ) -> impl FnMut(parquet::errors::ParquetError) -> Self {
        move |source| Self::Parquet { operation, source }
    }
}
