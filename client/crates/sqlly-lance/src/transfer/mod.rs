//! Bounded, cancellable import/export between Lance tables and files.
//!
//! `export` streams batches to CSV / JSON Lines / Arrow IPC / Parquet, `import`
//! inspects, reviews and plans appends, `schema` infers and validates schemas,
//! `validation` checks limits and rows, and `paths` keeps every file under the
//! caller's approved root.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;

use arrow_schema::ArrowError;
use serde::{Deserialize, Serialize};

use crate::error::LanceError;
use crate::mutation::MAX_MUTATION_ROWS;

mod checkpoint;
mod checksum;
mod code;
mod convert;
mod csv_nested;
mod export;
mod import;
mod io;
mod loss;
mod media_folder;
mod paths;
mod reader;
mod schema;
mod scope;
mod validation;

pub use checkpoint::{
    ChunkedImportOptions, ChunkedImportReport, ChunkedImportStatus, DEFAULT_CHECKPOINT_ROWS,
    IMPORT_STAGING_DIRECTORY, MAX_CHUNKED_IMPORT_ROWS, PartialImport, RecoveryAction, RunState,
    discard_partial_import, list_partial_imports, publish_partial_import, resume_chunked_import,
    review_matches_run, start_chunked_import,
};
pub use checksum::RowChecksum;
pub use code::{
    GeneratedTransferCode, RecipeFormat, TRANSFER_RECIPE_VERSION, TransferCodeLanguage,
    TransferRecipe, generate_transfer_code,
};
pub use convert::{
    ConversionReport, ConversionStatus, ConversionValidation, ConvertOptions,
    ConvertValidationMode, DEFAULT_CONVERT_MAX_ROWS, DatasetFormat, LanceWriteReport,
    MAX_CONVERT_ROWS, convert_dataset, write_batches_to_lance,
};
pub use loss::{ConversionLoss, LossKind};
pub use media_folder::{
    DEFAULT_MEDIA_BATCH_BYTES, DEFAULT_MEDIA_FOLDER_MAX_DEPTH, DEFAULT_MEDIA_FOLDER_MAX_FILES,
    DEFAULT_MEDIA_QUARANTINE_DETAILS, MAX_MEDIA_FOLDER_DEPTH, MAX_MEDIA_FOLDER_FILES,
    MediaFolderOptions, MediaManifest, MediaManifestBatches, MediaManifestEntry,
    MediaQuarantineEntry, MediaQuarantineReason, MediaScanStatus, MediaStorage,
    media_manifest_batches, media_manifest_schema, scan_media_folder,
};

pub use export::{
    ExportOptions, ExportReport, ExportStatus, ParquetCompression, SCORE_FIELD_NAMES,
    export_batches,
};
pub use import::{
    ImportColumnMapping, ImportInspection, ImportInspectionOptions, ImportOptions, ImportRejection,
    ImportReport, ImportReview, ImportStatus, PlannedImport, RejectionPolicy, RejectionReason,
    ReviewedImport, inspect_import, plan_import, source_field,
};
pub use scope::{ExportKey, ExportScope, MAX_EXPORT_KEYS, ScopedExportSource, export_scope_sql};

pub const DEFAULT_TRANSFER_BATCH_ROWS: usize = 1_024;
pub const MAX_TRANSFER_BATCH_ROWS: usize = 8_192;
pub const DEFAULT_TRANSFER_MAX_ROWS: u64 = MAX_MUTATION_ROWS as u64;
pub const MAX_TRANSFER_ROWS: u64 = MAX_MUTATION_ROWS as u64;
pub const DEFAULT_TRANSFER_MAX_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_TRANSFER_FILE_BYTES: u64 = 1024 * 1024 * 1024;
pub const DEFAULT_TRANSFER_MEMORY_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_TRANSFER_COLUMNS: usize = 1_024;
pub const DEFAULT_IMPORT_SAMPLE_ROWS: usize = 256;
pub const MAX_IMPORT_SAMPLE_ROWS: usize = 10_000;
pub const DEFAULT_IMPORT_REJECTION_DETAILS: usize = 1_000;
pub const CSV_LOSSY_WARNING: &str = "CSV is lossy: null and empty values can be indistinguishable, nested values (lists, vectors, structs, maps) are written as JSON text, and binary values and Arrow type metadata are not preserved faithfully; use Arrow IPC or Parquet for faithful Arrow roundtrips.";

pub(super) static NEXT_TRANSFER_ID: AtomicU64 = AtomicU64::new(1);
pub(super) static NEXT_TEMP_FILE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferFormat {
    Csv,
    JsonLines,
    ArrowIpc,
    Parquet,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferPhase {
    Inspect,
    Import,
    Export,
    Convert,
    Validate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferProgress {
    pub phase: TransferPhase,
    pub rows: u64,
    pub bytes: u64,
    pub batches: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferWarning {
    pub code: String,
    pub message: String,
}

impl TransferWarning {
    pub(super) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    pub(super) fn csv_lossy() -> Self {
        Self::new("csv_lossy", CSV_LOSSY_WARNING)
    }
}

fn path_error(path: &Path, reason: impl Into<String>) -> LanceError {
    LanceError::InvalidPath {
        path: path.to_path_buf(),
        reason: reason.into(),
    }
}

fn io_error(operation: &'static str, path: PathBuf, source: std::io::Error) -> LanceError {
    LanceError::Io {
        operation,
        path,
        source,
    }
}

fn invalid(parameter: &'static str, reason: impl Into<String>) -> LanceError {
    LanceError::InvalidInput {
        parameter,
        reason: reason.into(),
    }
}

fn arrow_error(operation: &'static str) -> impl FnMut(ArrowError) -> LanceError {
    move |source| LanceError::Arrow { operation, source }
}

fn parquet_error(
    operation: &'static str,
) -> impl FnMut(parquet::errors::ParquetError) -> LanceError {
    LanceError::parquet(operation)
}
