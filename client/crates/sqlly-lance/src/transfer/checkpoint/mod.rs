//! Chunked, checkpointed import of a reviewed file into a new raw Lance
//! dataset, with explicit recovery of aborted runs.
//!
//! Semantics (also the contract the UI presents):
//!
//! - Appends to an existing table stay a single atomic commit through
//!   [`super::plan_import`]; they never leave a partial state, so they have no
//!   recovery. Chunked import only ever creates a *new* dataset.
//! - A run writes to `<root>/.sqlly-imports/<run_id>.lance` and records a
//!   checkpoint in `<root>/.sqlly-imports/<run_id>.json` after every committed
//!   chunk: the staging version and how many source rows that version covers.
//!   The checkpoint is written only after the Lance commit succeeded.
//! - The finished staging dataset is renamed to `<root>/<table>.lance` and the
//!   checkpoint removed. Until then the run is a partial import, listed by
//!   [`list_partial_imports`].
//! - Recovery is always an explicit choice: [`discard_partial_import`] deletes
//!   the staging data, or [`resume_chunked_import`] continues. Resume requires
//!   the same unchanged source and the same review. If the staging dataset is
//!   ahead of its checkpoint (a commit landed but the checkpoint write did not)
//!   that uncheckpointed version is rolled back with a conditional restore and
//!   its rows are re-read from the source, so no row is imported twice. Nothing
//!   is retried automatically.
//! - Runs that stopped on a rejected row, a decode failure or the row limit can
//!   only be discarded: resuming would hit the same input again.

mod store;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use arrow_array::RecordBatch;
use chrono::Utc;
use futures::StreamExt;
use lance::Dataset;
use lance::dataset::{CommitBuilder, InsertBuilder, WriteMode, WriteParams};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use store::{
    CHECKPOINT_FORMAT_VERSION, Checkpoint, RunPaths, modified_nanos, new_run_id, read_checkpoint,
    reconcile_staging, review_fingerprint, write_checkpoint,
};
pub use store::{
    PartialImport, RecoveryAction, discard_partial_import, list_partial_imports,
    publish_partial_import,
};

use super::import::{ImportProjector, ImportRejection, RejectionPolicy, ReviewedImport};
use super::paths::fingerprint;
use super::reader::SourceReader;
use super::validation::{
    RejectionLog, filter_valid_rows, validate_batch_arrays, validate_import_rows,
};
use super::{
    DEFAULT_IMPORT_REJECTION_DETAILS, DEFAULT_TRANSFER_BATCH_ROWS, DEFAULT_TRANSFER_MEMORY_BYTES,
    MAX_TRANSFER_BATCH_ROWS, MAX_TRANSFER_ROWS, TransferFormat, TransferPhase, TransferProgress,
    TransferWarning, invalid, io_error, path_error,
};
use crate::error::{LanceError, Result};

pub const IMPORT_STAGING_DIRECTORY: &str = ".sqlly-imports";
pub const DEFAULT_CHECKPOINT_ROWS: u64 = 65_536;
pub const MAX_CHUNKED_IMPORT_ROWS: u64 = 1_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkedImportOptions {
    pub batch_rows: usize,
    /// Source rows per committed chunk (and therefore per checkpoint).
    pub checkpoint_rows: u64,
    /// A chunk is committed early once its accepted rows use this much memory.
    pub max_chunk_memory_bytes: usize,
    pub max_rows: u64,
    pub rejection_detail_limit: usize,
}

impl Default for ChunkedImportOptions {
    fn default() -> Self {
        Self {
            batch_rows: DEFAULT_TRANSFER_BATCH_ROWS,
            checkpoint_rows: DEFAULT_CHECKPOINT_ROWS,
            max_chunk_memory_bytes: DEFAULT_TRANSFER_MEMORY_BYTES,
            max_rows: MAX_CHUNKED_IMPORT_ROWS,
            rejection_detail_limit: DEFAULT_IMPORT_REJECTION_DETAILS,
        }
    }
}

/// Lifecycle of a run as recorded in its checkpoint file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    /// Still running, or stopped by cancellation or a crash: resumable.
    InProgress,
    /// Stopped on input that would stop it again: discard only.
    Failed,
    /// Every chunk is committed but the dataset is not yet published.
    Completed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkedImportStatus {
    Published,
    Cancelled,
    /// An I/O or commit error stopped the run after its last checkpoint; it
    /// can be resumed.
    Interrupted,
    Rejected,
    Aborted,
    RowLimitReached,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkedImportReport {
    pub run_id: String,
    pub status: ChunkedImportStatus,
    /// Set once the dataset was published.
    pub dataset: Option<PathBuf>,
    pub staging_version: Option<u64>,
    pub source_rows: u64,
    pub accepted_rows: u64,
    pub rejected_rows: u64,
    pub checkpoints: u64,
    /// Source rows skipped because a previous run had committed them.
    pub resumed_from_rows: u64,
    /// Staging version rolled back because it was never checkpointed.
    pub rolled_back_version: Option<u64>,
    pub rejections: Vec<ImportRejection>,
    pub rejection_details_truncated: bool,
    pub failure: Option<String>,
    pub warnings: Vec<TransferWarning>,
}

/// Starts a new chunked import of `reviewed` into `<root>/<table>.lance`.
pub async fn start_chunked_import<F>(
    reviewed: &ReviewedImport,
    options: ChunkedImportOptions,
    cancellation: &CancellationToken,
    progress: F,
) -> Result<ChunkedImportReport>
where
    F: FnMut(TransferProgress) + Send,
{
    validate_options(options)?;
    let paths = RunPaths::new(reviewed, &new_run_id())?;
    if fs::symlink_metadata(&paths.destination).is_ok() {
        return Err(path_error(
            &paths.destination,
            "the destination dataset already exists; chunked imports only create new datasets",
        ));
    }
    let source = fingerprint(&reviewed.inspection.path)?;
    if source != reviewed.inspection.fingerprint {
        return Err(invalid(
            "source",
            "the source changed since inspection; inspect it again",
        ));
    }
    let now = Utc::now();
    let checkpoint = Checkpoint {
        format_version: CHECKPOINT_FORMAT_VERSION,
        run_id: paths.run_id.clone(),
        table: reviewed.review.table.clone(),
        source_path: reviewed.inspection.path.clone(),
        source_len: source.len,
        source_modified_nanos: modified_nanos(&source),
        review_fingerprint: review_fingerprint(reviewed),
        state: RunState::InProgress,
        staging_version: None,
        committed_source_rows: 0,
        accepted_rows: 0,
        rejected_rows: 0,
        checkpoints: 0,
        failure: None,
        started_at: now,
        updated_at: now,
    };
    write_checkpoint(&paths, &checkpoint)?;
    run(
        reviewed,
        paths,
        checkpoint,
        None,
        options,
        cancellation,
        progress,
    )
    .await
}

/// Whether run `run_id` was started with this same review.
pub fn review_matches_run(reviewed: &ReviewedImport, run_id: &str) -> Result<bool> {
    let paths = RunPaths::new(reviewed, run_id)?;
    let checkpoint = read_checkpoint(&paths.checkpoint)?;
    Ok(checkpoint.review_fingerprint == review_fingerprint(reviewed))
}

/// Resumes run `run_id` from its last checkpoint. `reviewed` must come from a
/// fresh inspection of the same unchanged source with the same review.
pub async fn resume_chunked_import<F>(
    reviewed: &ReviewedImport,
    run_id: &str,
    options: ChunkedImportOptions,
    cancellation: &CancellationToken,
    progress: F,
) -> Result<ChunkedImportReport>
where
    F: FnMut(TransferProgress) + Send,
{
    validate_options(options)?;
    let paths = RunPaths::new(reviewed, run_id)?;
    let mut checkpoint = read_checkpoint(&paths.checkpoint)?;
    if checkpoint.run_id != run_id || checkpoint.table != reviewed.review.table {
        return Err(invalid(
            "run_id",
            "the checkpoint belongs to another import",
        ));
    }
    if checkpoint.state == RunState::Failed {
        return Err(invalid(
            "run_id",
            "this import stopped on input that would stop it again; discard it instead",
        ));
    }
    if checkpoint.review_fingerprint != review_fingerprint(reviewed) {
        return Err(invalid(
            "review",
            "the review differs from the one this import started with; discard it or review it identically",
        ));
    }
    let source = fingerprint(&reviewed.inspection.path)?;
    if checkpoint.source_path != reviewed.inspection.path
        || source != reviewed.inspection.fingerprint
        || source.len != checkpoint.source_len
        || modified_nanos(&source) != checkpoint.source_modified_nanos
    {
        return Err(invalid(
            "source",
            "the source changed since this import started; discard it",
        ));
    }
    let rolled_back = reconcile_staging(&paths, &mut checkpoint).await?;
    run(
        reviewed,
        paths,
        checkpoint,
        rolled_back,
        options,
        cancellation,
        progress,
    )
    .await
}

fn validate_options(options: ChunkedImportOptions) -> Result<()> {
    if options.batch_rows == 0 || options.batch_rows > MAX_TRANSFER_BATCH_ROWS {
        return Err(invalid(
            "batch_rows",
            format!("batch rows must be in 1..={MAX_TRANSFER_BATCH_ROWS}"),
        ));
    }
    if options.checkpoint_rows == 0 || options.checkpoint_rows > MAX_TRANSFER_ROWS {
        return Err(invalid(
            "checkpoint_rows",
            format!("checkpoint rows must be in 1..={MAX_TRANSFER_ROWS}"),
        ));
    }
    if options.max_chunk_memory_bytes == 0 {
        return Err(invalid(
            "max_chunk_memory_bytes",
            "memory limit must be positive",
        ));
    }
    if options.max_rows == 0 || options.max_rows > MAX_CHUNKED_IMPORT_ROWS {
        return Err(invalid(
            "max_rows",
            format!("row limit must be in 1..={MAX_CHUNKED_IMPORT_ROWS}"),
        ));
    }
    if options.rejection_detail_limit == 0
        || options.rejection_detail_limit > DEFAULT_IMPORT_REJECTION_DETAILS
    {
        return Err(invalid(
            "rejection_detail_limit",
            format!("rejection details must be in 1..={DEFAULT_IMPORT_REJECTION_DETAILS}"),
        ));
    }
    Ok(())
}

struct Chunk {
    batches: Vec<RecordBatch>,
    source_rows: u64,
    rejected_rows: u64,
    memory: usize,
}

impl Chunk {
    fn new() -> Self {
        Self {
            batches: Vec::new(),
            source_rows: 0,
            rejected_rows: 0,
            memory: 0,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run<F>(
    reviewed: &ReviewedImport,
    paths: RunPaths,
    mut checkpoint: Checkpoint,
    rolled_back_version: Option<u64>,
    options: ChunkedImportOptions,
    cancellation: &CancellationToken,
    mut progress: F,
) -> Result<ChunkedImportReport>
where
    F: FnMut(TransferProgress) + Send,
{
    let resumed_from_rows = checkpoint.committed_source_rows;
    let mut report = ChunkedImportReport {
        run_id: paths.run_id.clone(),
        status: ChunkedImportStatus::Aborted,
        dataset: None,
        staging_version: checkpoint.staging_version,
        source_rows: checkpoint.committed_source_rows,
        accepted_rows: checkpoint.accepted_rows,
        rejected_rows: checkpoint.rejected_rows,
        checkpoints: checkpoint.checkpoints,
        resumed_from_rows,
        rolled_back_version,
        rejections: Vec::new(),
        rejection_details_truncated: false,
        failure: None,
        warnings: reviewed.inspection.warnings.clone(),
    };
    if checkpoint.state == RunState::InProgress {
        let outcome = import_chunks(
            reviewed,
            &paths,
            &mut checkpoint,
            &mut report,
            options,
            cancellation,
            &mut progress,
        )
        .await;
        if let Err(error) = outcome {
            // Commit/IO failures keep the run resumable from its checkpoint.
            report.status = ChunkedImportStatus::Interrupted;
            report.failure = Some(error.to_string());
            return Ok(report);
        }
        if matches!(
            report.status,
            ChunkedImportStatus::Rejected
                | ChunkedImportStatus::Aborted
                | ChunkedImportStatus::RowLimitReached
        ) {
            checkpoint.state = RunState::Failed;
            checkpoint.failure = report.failure.clone();
            checkpoint.updated_at = Utc::now();
            write_checkpoint(&paths, &checkpoint)?;
            return Ok(report);
        }
        if report.status == ChunkedImportStatus::Cancelled {
            return Ok(report);
        }
        checkpoint.state = RunState::Completed;
        checkpoint.updated_at = Utc::now();
        write_checkpoint(&paths, &checkpoint)?;
    }
    if fs::symlink_metadata(&paths.destination).is_ok() {
        report.status = ChunkedImportStatus::Aborted;
        report.failure = Some(
            "the destination dataset appeared during the import; nothing was overwritten"
                .to_owned(),
        );
        return Ok(report);
    }
    fs::rename(&paths.staging, &paths.destination).map_err(|source| {
        io_error(
            "publish imported dataset to",
            paths.destination.clone(),
            source,
        )
    })?;
    fs::remove_file(&paths.checkpoint)
        .map_err(|source| io_error("remove import checkpoint", paths.checkpoint.clone(), source))?;
    report.status = ChunkedImportStatus::Published;
    report.dataset = Some(paths.destination);
    Ok(report)
}

/// Reads the source from the checkpoint onwards and commits chunk by chunk.
/// Sets `report.status` to `Published` (meaning: all chunks committed),
/// `Cancelled`, `Rejected`, `Aborted` or `RowLimitReached`.
async fn import_chunks<F>(
    reviewed: &ReviewedImport,
    paths: &RunPaths,
    checkpoint: &mut Checkpoint,
    report: &mut ChunkedImportReport,
    options: ChunkedImportOptions,
    cancellation: &CancellationToken,
    progress: &mut F,
) -> Result<()>
where
    F: FnMut(TransferProgress) + Send,
{
    let inspection = &reviewed.inspection;
    let (projector, decode_schema, source_projection) = ImportProjector::compile(reviewed)?;
    // Skip committed source rows inside the reader (pushing down Parquet row
    // groups/offsets and skipping raw batches before validation/projection).
    let reader = SourceReader::open_configured(
        &inspection.path,
        inspection.format,
        decode_schema,
        options.batch_rows,
        inspection.options,
        source_projection.as_deref(),
        checkpoint.committed_source_rows,
    )?;
    let mut batches = reader.into_async_stream(4, cancellation.clone(), "source");
    let mut rejected_in_run = 0_u64;
    let mut chunk = Chunk::new();
    let mut staging_dataset: Option<Arc<Dataset>> = None;

    loop {
        if cancellation.is_cancelled() {
            report.status = ChunkedImportStatus::Cancelled;
            return Ok(());
        }
        let next = tokio::select! {
            _ = cancellation.cancelled() => {
                report.status = ChunkedImportStatus::Cancelled;
                return Ok(());
            }
            next = batches.next() => next,
        };
        let batch = match next {
            Some(Ok(batch)) => batch,
            Some(Err(error)) => {
                report.status = ChunkedImportStatus::Aborted;
                report.failure = Some(format!("source decoding failed: {error}"));
                return Ok(());
            }
            None => break,
        };
        if batch.num_rows() == 0 {
            continue;
        }
        if inspection.format == TransferFormat::ArrowIpc
            && let Err(error) = validate_batch_arrays(&batch)
        {
            report.status = ChunkedImportStatus::Aborted;
            report.failure = Some(format!("invalid Arrow input: {error}"));
            return Ok(());
        }
        let (projected, cell_errors) = match projector.project(&batch) {
            Ok(projected) => projected,
            Err(error) => {
                report.status = ChunkedImportStatus::Aborted;
                report.failure = Some(error.to_string());
                return Ok(());
            }
        };
        let rows = projected.num_rows() as u64;
        if report.source_rows + chunk.source_rows + rows > options.max_rows {
            report.status = ChunkedImportStatus::RowLimitReached;
            report.failure = Some(format!(
                "the source has more than {} rows; the import stopped",
                options.max_rows
            ));
            return Ok(());
        }
        let first_row = report.source_rows + chunk.source_rows + 1;
        let rejected_before = rejected_in_run;
        let mut log = RejectionLog {
            rejections: &mut report.rejections,
            rejected_rows: &mut rejected_in_run,
            quarantined_rows: None,
            truncated: &mut report.rejection_details_truncated,
        };
        let validation = validate_import_rows(
            &projected,
            &reviewed.review.schema,
            &cell_errors,
            0,
            first_row,
            reviewed.review.rejection_policy,
            options.rejection_detail_limit,
            &mut log,
        )?;
        let Some(validation) = validation else {
            report.rejected_rows = checkpoint.rejected_rows
                + chunk.rejected_rows
                + (rejected_in_run - rejected_before);
            report.status = ChunkedImportStatus::Rejected;
            report.failure =
                Some("a row violated the reviewed schema; the import stopped".to_owned());
            return Ok(());
        };
        let accepted = filter_valid_rows(&projected, validation, &reviewed.review.schema)?;
        chunk.source_rows += rows;
        chunk.memory += accepted.get_array_memory_size();
        if accepted.num_rows() > 0 {
            chunk.batches.push(accepted);
        }
        chunk.rejected_rows += rejected_in_run - rejected_before;
        if chunk.source_rows >= options.checkpoint_rows
            || chunk.memory >= options.max_chunk_memory_bytes
        {
            if !commit_chunk(
                paths,
                checkpoint,
                report,
                &mut chunk,
                &mut staging_dataset,
                cancellation,
            )
            .await?
            {
                return Ok(());
            }
            progress(TransferProgress {
                phase: TransferPhase::Import,
                rows: report.source_rows,
                bytes: 0,
                batches: report.checkpoints,
            });
        }
    }
    if !commit_chunk(
        paths,
        checkpoint,
        report,
        &mut chunk,
        &mut staging_dataset,
        cancellation,
    )
    .await?
    {
        return Ok(());
    }
    // Release any open dataset handles before returning so publish rename
    // succeeds cleanly on Windows.
    drop(staging_dataset);

    if fingerprint(&inspection.path)? != inspection.fingerprint {
        report.status = ChunkedImportStatus::Aborted;
        report.failure = Some("the source changed while it was being read".to_owned());
        return Ok(());
    }
    if report.accepted_rows == 0 {
        report.status = ChunkedImportStatus::Rejected;
        report.failure = Some("the import contains no accepted rows".to_owned());
        return Ok(());
    }
    if reviewed.review.rejection_policy == RejectionPolicy::QuarantineRows
        && report.rejected_rows > 0
    {
        report.warnings.push(TransferWarning::new(
            "partial_import",
            format!(
                "{} rows were quarantined; {} accepted rows were imported.",
                report.rejected_rows, report.accepted_rows
            ),
        ));
    }
    progress(TransferProgress {
        phase: TransferPhase::Import,
        rows: report.source_rows,
        bytes: 0,
        batches: report.checkpoints,
    });
    report.status = ChunkedImportStatus::Published;
    Ok(())
}

/// Commits the buffered chunk (if it has rows) and then, and only then,
/// advances the checkpoint past its source rows. Returns false when the run
/// was cancelled instead; the chunk is dropped and resume re-reads it.
async fn commit_chunk(
    paths: &RunPaths,
    checkpoint: &mut Checkpoint,
    report: &mut ChunkedImportReport,
    chunk: &mut Chunk,
    staging_dataset: &mut Option<Arc<Dataset>>,
    cancellation: &CancellationToken,
) -> Result<bool> {
    if chunk.source_rows == 0 {
        return Ok(true);
    }
    if cancellation.is_cancelled() {
        *chunk = Chunk::new();
        report.status = ChunkedImportStatus::Cancelled;
        return Ok(false);
    }
    let batches = std::mem::take(&mut chunk.batches);
    let accepted = batches
        .iter()
        .map(|batch| batch.num_rows() as u64)
        .sum::<u64>();
    if !batches.is_empty() {
        let version = match checkpoint.staging_version {
            None => {
                let params = WriteParams {
                    mode: WriteMode::Create,
                    ..Default::default()
                };
                let created = InsertBuilder::new(paths.staging_uri.as_str())
                    .with_params(&params)
                    .execute(batches)
                    .await
                    .map_err(LanceError::lance("create staging dataset"))?;
                let version = created.version().version;
                *staging_dataset = Some(Arc::new(created));
                version
            }
            Some(expected) => {
                let dataset = if let Some(open) = staging_dataset.as_ref() {
                    open.clone()
                } else {
                    let dataset = Dataset::open(&paths.staging_uri)
                        .await
                        .map_err(LanceError::lance("open staging dataset"))?;
                    let latest = dataset
                        .latest_version_id()
                        .await
                        .map_err(LanceError::lance("read staging head"))?;
                    if latest != expected {
                        return Err(invalid(
                            "checkpoint",
                            format!(
                                "staging dataset moved from version {expected} to {latest} outside this import"
                            ),
                        ));
                    }
                    Arc::new(
                        dataset
                            .checkout_version(expected)
                            .await
                            .map_err(LanceError::lance("check out staging head"))?,
                    )
                };
                let params = WriteParams {
                    mode: WriteMode::Append,
                    ..Default::default()
                };
                let transaction = InsertBuilder::new(dataset.clone())
                    .with_params(&params)
                    .execute_uncommitted(batches)
                    .await
                    .map_err(LanceError::lance("stage import chunk"))?;
                let committed = CommitBuilder::new(dataset)
                    .with_max_retries(0)
                    .execute(transaction)
                    .await
                    .map_err(LanceError::lance("commit import chunk"))?;
                let version = committed.version().version;
                *staging_dataset = Some(Arc::new(committed));
                version
            }
        };
        checkpoint.staging_version = Some(version);
        report.staging_version = Some(version);
    }
    checkpoint.committed_source_rows += chunk.source_rows;
    checkpoint.accepted_rows += accepted;
    checkpoint.rejected_rows += chunk.rejected_rows;
    checkpoint.checkpoints += 1;
    checkpoint.updated_at = Utc::now();
    write_checkpoint(paths, checkpoint)?;
    report.source_rows = checkpoint.committed_source_rows;
    report.accepted_rows = checkpoint.accepted_rows;
    report.rejected_rows = checkpoint.rejected_rows;
    report.checkpoints = checkpoint.checkpoints;
    *chunk = Chunk::new();
    Ok(true)
}
