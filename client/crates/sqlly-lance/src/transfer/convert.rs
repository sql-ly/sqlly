//! Raw Lance ⇄ Parquet ⇄ Arrow IPC conversion with a loss report and
//! validation by reopening the output.
//!
//! Every conversion streams batches (bounded memory), writes to a temporary
//! sibling of the destination and publishes it only after the write finished;
//! a cancelled, failed or over-limit conversion leaves nothing behind. After
//! publishing, the output is reopened and its column types, row count and an
//! order-sensitive row checksum are compared with what was read from the
//! source. Lance → Lance is not offered: a dataset copy belongs to dataset
//! history, not to format conversion.

use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use arrow_array::RecordBatch;
use arrow_schema::{DataType, Schema, SchemaRef};
use datafusion::error::DataFusionError;
use datafusion::execution::SendableRecordBatchStream;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use futures::{Stream, StreamExt, TryStreamExt};
use lance::Dataset;
use lance::dataset::{InsertBuilder, WriteMode, WriteParams};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::checksum::{RowChecksum, RowHasher};
use super::export::{ExportOptions, ExportStatus, export_validated};
use super::import::ImportInspectionOptions;
use super::io::{StagingDirectory, TRANSFER_IO_BUFFER_BYTES};
use super::loss::{ConversionLoss, compare_schemas, physical_types_match};
use super::paths::{canonical_root, input_path, output_path};
use super::reader::SourceReader;
use super::schema::validate_schema;
use super::{
    DEFAULT_TRANSFER_BATCH_ROWS, DEFAULT_TRANSFER_MAX_BYTES, MAX_TRANSFER_BATCH_ROWS,
    MAX_TRANSFER_FILE_BYTES, TransferFormat, TransferPhase, TransferProgress, TransferWarning,
    arrow_error, invalid, io_error, parquet_error, path_error,
};
use crate::error::{LanceError, Result};
use crate::path::{sdk_path, validate_raw};

pub const DEFAULT_CONVERT_MAX_ROWS: u64 = 10_000_000;
pub const MAX_CONVERT_ROWS: u64 = 1_000_000_000;
const REOPEN_HASH_MIN_BATCH_ROWS: usize = 32_768;
const WIDE_VECTOR_DIM_THRESHOLD: i32 = 128;
const VALIDATE_PROGRESS_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatasetFormat {
    /// A raw Lance dataset directory (`*.lance`).
    Lance,
    Parquet,
    ArrowIpc,
}

impl DatasetFormat {
    fn file_format(self) -> Option<TransferFormat> {
        match self {
            Self::Lance => None,
            Self::Parquet => Some(TransferFormat::Parquet),
            Self::ArrowIpc => Some(TransferFormat::ArrowIpc),
        }
    }
}

/// How post-publish validation verifies the converted output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConvertValidationMode {
    /// Reopen the output and verify schema types, row count, and an
    /// order-sensitive SHA-256 row checksum over every row.
    #[default]
    FullRowChecksum,
    /// Reopen the output and verify schema types and row count from metadata
    /// without re-reading and hashing every row.
    MetadataOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConvertOptions {
    pub batch_rows: usize,
    /// More source rows than this stops the conversion; nothing is published.
    pub max_rows: u64,
    /// Upper bound for a Parquet/Arrow IPC source file and for a Parquet/Arrow
    /// IPC output file. Lance output size is not bounded by this value.
    pub max_file_bytes: u64,
    /// Validation mode run after publishing the output.
    pub validation: ConvertValidationMode,
}

impl Default for ConvertOptions {
    fn default() -> Self {
        Self {
            batch_rows: DEFAULT_TRANSFER_BATCH_ROWS,
            max_rows: DEFAULT_CONVERT_MAX_ROWS,
            max_file_bytes: DEFAULT_TRANSFER_MAX_BYTES,
            validation: ConvertValidationMode::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversionStatus {
    /// Published, reopened, and types, row count and checksum all matched.
    Validated,
    /// Published and reopened, but validation found a difference; see
    /// [`ConversionValidation`]. The output is kept so it can be inspected.
    ValidationFailed,
    RowLimitReached,
    ByteLimitReached,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversionValidation {
    pub source_rows: u64,
    pub output_rows: u64,
    pub row_count_matches: bool,
    /// Column names, order and physical types are the same (nested field names,
    /// nullability and metadata are reported as losses instead).
    pub types_match: bool,
    pub source_checksum: RowChecksum,
    pub output_checksum: RowChecksum,
    /// `None` when a checksum could not be computed or types differ, so the
    /// values cannot be compared byte for byte.
    pub checksum_matches: Option<bool>,
}

impl ConversionValidation {
    pub fn passed(&self) -> bool {
        self.row_count_matches && self.types_match && self.checksum_matches != Some(false)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversionReport {
    pub status: ConversionStatus,
    pub source_format: DatasetFormat,
    pub target_format: DatasetFormat,
    pub output: Option<PathBuf>,
    /// Lance version read when the source is a Lance dataset.
    pub source_version: Option<u64>,
    pub rows: u64,
    pub losses: Vec<ConversionLoss>,
    pub validation: Option<ConversionValidation>,
    pub warnings: Vec<TransferWarning>,
}

/// Outcome of streaming record batches directly into a new staged raw Lance
/// dataset via [`write_batches_to_lance`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanceWriteReport {
    pub status: ExportStatus,
    pub output: Option<PathBuf>,
    pub rows: u64,
    pub batches: u64,
}

impl LanceWriteReport {
    pub fn is_complete(&self) -> bool {
        self.status == ExportStatus::Completed
    }
}

/// Streams `batches` directly into a new staged `<target>.lance` dataset under
/// `root` and publishes it atomically on completion. A cancelled, failed or
/// over-limit write removes its staging directory and leaves `target` untouched.
#[allow(clippy::too_many_arguments)]
pub async fn write_batches_to_lance<S, F>(
    root: impl AsRef<Path>,
    target: impl AsRef<Path>,
    schema: SchemaRef,
    batches: S,
    max_rows: u64,
    cancellation: &CancellationToken,
    mut progress: F,
) -> Result<LanceWriteReport>
where
    S: Stream<Item = Result<RecordBatch>> + Send,
    F: FnMut(TransferProgress) + Send,
{
    validate_schema(&schema, "schema")?;
    if max_rows == 0 || max_rows > MAX_CONVERT_ROWS {
        return Err(invalid(
            "max_rows",
            format!("row limit must be in 1..={MAX_CONVERT_ROWS}"),
        ));
    }
    let root = canonical_root(root.as_ref())?;
    let destination = output_path(&root, target.as_ref())?;
    if destination.extension().and_then(|value| value.to_str()) != Some("lance") {
        return Err(path_error(
            target.as_ref(),
            "a Lance dataset name must end in .lance",
        ));
    }
    let staging = StagingDirectory::reserve(&destination)?;
    let uri = sdk_path(&staging.path).ok_or_else(|| {
        path_error(
            target.as_ref(),
            "local paths must be valid UTF-8 for the Lance SDK",
        )
    })?;

    let (tx, rx) = mpsc::channel::<std::result::Result<RecordBatch, DataFusionError>>(4);
    let stream: SendableRecordBatchStream = Box::pin(RecordBatchStreamAdapter::new(
        schema.clone(),
        DataFusionReceiverStream { rx },
    ));
    let params = WriteParams {
        mode: WriteMode::Create,
        ..Default::default()
    };

    let builder = InsertBuilder::new(uri.as_str()).with_params(&params);
    let write_future = builder.execute_stream(stream);

    let producer_schema = schema.clone();
    let producer_future = async move {
        futures::pin_mut!(batches);
        let mut rows = 0_u64;
        let mut batch_count = 0_u64;
        let mut status = ExportStatus::Completed;
        let mut error: Option<LanceError> = None;

        loop {
            if cancellation.is_cancelled() {
                status = ExportStatus::Cancelled;
                let _ = tx
                    .send(Err(DataFusionError::External(Box::new(
                        LanceError::Cancelled,
                    ))))
                    .await;
                break;
            }
            let next = tokio::select! {
                _ = cancellation.cancelled() => {
                    status = ExportStatus::Cancelled;
                    let _ = tx
                        .send(Err(DataFusionError::External(Box::new(
                            LanceError::Cancelled,
                        ))))
                        .await;
                    break;
                }
                next = batches.next() => next,
            };
            let Some(item) = next else {
                break;
            };
            let batch = match item.and_then(|batch| align(batch, &producer_schema)) {
                Ok(batch) => batch,
                Err(err) => {
                    let _ = tx
                        .send(Err(DataFusionError::Execution(err.to_string())))
                        .await;
                    error = Some(err);
                    break;
                }
            };
            let next_rows = rows.saturating_add(batch.num_rows() as u64);
            if next_rows > max_rows {
                status = ExportStatus::RowLimitReached;
                let _ = tx
                    .send(Err(DataFusionError::Execution(
                        "row limit reached".to_owned(),
                    )))
                    .await;
                break;
            }
            let send = tokio::select! {
                _ = cancellation.cancelled() => {
                    status = ExportStatus::Cancelled;
                    let _ = tx
                        .send(Err(DataFusionError::External(Box::new(
                            LanceError::Cancelled,
                        ))))
                        .await;
                    break;
                }
                send = tx.send(Ok(batch)) => send,
            };
            if send.is_err() {
                break;
            }
            rows = next_rows;
            batch_count += 1;
            progress(TransferProgress {
                phase: TransferPhase::Convert,
                rows,
                bytes: 0,
                batches: batch_count,
            });
        }
        drop(tx);
        (status, rows, batch_count, error)
    };

    let ((status, rows, batch_count, producer_error), write_result) =
        futures::future::join(producer_future, write_future).await;

    if status == ExportStatus::Cancelled || cancellation.is_cancelled() {
        drop(staging);
        return Ok(LanceWriteReport {
            status: ExportStatus::Cancelled,
            output: None,
            rows,
            batches: batch_count,
        });
    }
    if status == ExportStatus::RowLimitReached {
        drop(staging);
        return Ok(LanceWriteReport {
            status: ExportStatus::RowLimitReached,
            output: None,
            rows,
            batches: batch_count,
        });
    }
    if let Some(error) = producer_error {
        drop(staging);
        return Err(error);
    }
    let dataset = write_result.map_err(LanceError::lance("write Lance dataset"))?;
    drop(dataset);
    staging.publish(&destination)?;
    Ok(LanceWriteReport {
        status: ExportStatus::Completed,
        output: Some(destination),
        rows,
        batches: batch_count,
    })
}

/// Converts `source` into a new `target` under the approved `root`. The target
/// must not exist. See the module docs for publish and validation semantics.
#[allow(clippy::too_many_arguments)]
pub async fn convert_dataset<F>(
    root: impl AsRef<Path>,
    source: impl AsRef<Path>,
    source_format: DatasetFormat,
    target: impl AsRef<Path>,
    target_format: DatasetFormat,
    options: ConvertOptions,
    cancellation: &CancellationToken,
    mut progress: F,
) -> Result<ConversionReport>
where
    F: FnMut(TransferProgress) + Send,
{
    validate_convert_options(options)?;
    if source_format == DatasetFormat::Lance && target_format == DatasetFormat::Lance {
        return Err(LanceError::unsupported(
            "convert Lance to Lance",
            "copying a dataset is not a format conversion",
        ));
    }
    let root = canonical_root(root.as_ref())?;
    let opened = open_source(&root, source.as_ref(), source_format, options).await?;
    validate_schema(&opened.schema, "source_schema")?;
    let hash_rows = options.validation == ConvertValidationMode::FullRowChecksum;
    let tap_counters = Arc::new(TapCounters::new(options.max_rows));
    let tap = Arc::new(Mutex::new(Tap::new(
        &opened.schema,
        hash_rows,
        tap_counters.clone(),
    )));
    let mut report = ConversionReport {
        status: ConversionStatus::Validated,
        source_format,
        target_format,
        output: None,
        source_version: opened.version,
        rows: 0,
        losses: Vec::new(),
        validation: None,
        warnings: Vec::new(),
    };

    let written = match target_format.file_format() {
        Some(format) => {
            write_file(
                &root,
                target.as_ref(),
                format,
                opened,
                &tap,
                &tap_counters,
                options,
                cancellation,
                &mut progress,
            )
            .await?
        }
        None => {
            write_lance(
                &root,
                target.as_ref(),
                opened,
                &tap,
                &tap_counters,
                cancellation,
                &mut progress,
            )
            .await?
        }
    };
    let source_rows = tap_counters.rows.load(Ordering::Relaxed);
    let (source_schema, source_checksum) = {
        let mut tap = tap.lock().expect("conversion tap");
        let hasher = std::mem::replace(&mut tap.hasher, RowHasher::new(&Schema::empty()));
        (tap.schema.clone(), hasher.finish())
    };
    report.rows = source_rows;
    let output = match written {
        Written::Published(path) => path,
        Written::Stopped(status) => {
            report.status = status;
            return Ok(report);
        }
    };
    report.output = Some(output.clone());

    let reopened = reopen_and_validate(
        &output,
        target_format,
        &source_schema,
        options,
        cancellation,
        |rows| {
            progress(TransferProgress {
                phase: TransferPhase::Validate,
                rows,
                bytes: 0,
                batches: 0,
            })
        },
    )
    .await?;
    report.losses = compare_schemas(&source_schema, &reopened.schema);
    let types_match = physical_types_match(&source_schema, &reopened.schema);
    let checksum_matches = match (&source_checksum, &reopened.checksum) {
        (RowChecksum::Sha256(source), RowChecksum::Sha256(output)) if types_match => {
            Some(source == output)
        }
        _ => None,
    };
    if checksum_matches.is_none() && options.validation == ConvertValidationMode::FullRowChecksum {
        report.warnings.push(TransferWarning::new(
            "checksum_unavailable",
            "Row values could not be compared by checksum; only types and row counts were validated.",
        ));
    }
    let validation = ConversionValidation {
        source_rows,
        output_rows: reopened.rows,
        row_count_matches: source_rows == reopened.rows,
        types_match,
        source_checksum,
        output_checksum: reopened.checksum,
        checksum_matches,
    };
    if !validation.passed() {
        report.status = ConversionStatus::ValidationFailed;
    }
    report.validation = Some(validation);
    Ok(report)
}

fn validate_convert_options(options: ConvertOptions) -> Result<()> {
    if options.batch_rows == 0 || options.batch_rows > MAX_TRANSFER_BATCH_ROWS {
        return Err(invalid(
            "batch_rows",
            format!("batch rows must be in 1..={MAX_TRANSFER_BATCH_ROWS}"),
        ));
    }
    if options.max_rows == 0 || options.max_rows > MAX_CONVERT_ROWS {
        return Err(invalid(
            "max_rows",
            format!("row limit must be in 1..={MAX_CONVERT_ROWS}"),
        ));
    }
    if options.max_file_bytes == 0 || options.max_file_bytes > MAX_TRANSFER_FILE_BYTES {
        return Err(invalid(
            "max_file_bytes",
            format!("byte limit must be in 1..={MAX_TRANSFER_FILE_BYTES}"),
        ));
    }
    Ok(())
}

/// Lock-free progress counters updated alongside [`Tap`].
struct TapCounters {
    rows: AtomicU64,
    max_rows: u64,
    over_limit: AtomicBool,
}

impl TapCounters {
    fn new(max_rows: u64) -> Self {
        Self {
            rows: AtomicU64::new(0),
            max_rows,
            over_limit: AtomicBool::new(false),
        }
    }
}

/// Counts and hashes every batch on its way from the source to the writer, and
/// stops the stream once the row limit is crossed.
struct Tap {
    schema: SchemaRef,
    hasher: RowHasher,
    counters: Arc<TapCounters>,
}

impl Tap {
    fn new(schema: &SchemaRef, hash_rows: bool, counters: Arc<TapCounters>) -> Self {
        let hasher = if hash_rows {
            RowHasher::new(schema)
        } else {
            RowHasher::unavailable("row checksum validation was skipped (metadata-only mode)")
        };
        Self {
            schema: schema.clone(),
            hasher,
            counters,
        }
    }

    fn observe(&mut self, batch: &RecordBatch) -> Result<()> {
        let total = self
            .counters
            .rows
            .fetch_add(batch.num_rows() as u64, Ordering::Relaxed)
            .saturating_add(batch.num_rows() as u64);
        if total > self.counters.max_rows {
            self.counters.over_limit.store(true, Ordering::Relaxed);
            return Err(invalid(
                "max_rows",
                format!(
                    "the source has more than {} rows; nothing was published",
                    self.counters.max_rows
                ),
            ));
        }
        self.hasher.update(batch)
    }
}

type BoxedBatches = Pin<Box<dyn Stream<Item = Result<RecordBatch>> + Send>>;

enum SourceBatches {
    File(Box<SourceReader>),
    Lance(BoxedBatches),
}

struct OpenedSource {
    schema: SchemaRef,
    version: Option<u64>,
    batches: SourceBatches,
}

async fn open_source(
    root: &Path,
    source: &Path,
    format: DatasetFormat,
    options: ConvertOptions,
) -> Result<OpenedSource> {
    if let Some(file_format) = format.file_format() {
        let (path, _) = input_path(root, source, options.max_file_bytes)?;
        let read_options = ImportInspectionOptions {
            batch_rows: options.batch_rows,
            max_file_bytes: options.max_file_bytes,
            ..Default::default()
        };
        let (schema, reader) =
            SourceReader::open_with_schema(&path, file_format, options.batch_rows, read_options)?;
        return Ok(OpenedSource {
            schema,
            version: None,
            batches: SourceBatches::File(Box::new(reader)),
        });
    }
    let directory = lance_source(root, source)?;
    let uri = sdk_path(&directory)
        .ok_or_else(|| path_error(source, "local paths must be valid UTF-8 for the Lance SDK"))?;
    let dataset = Dataset::open(&uri)
        .await
        .map_err(LanceError::lance("open conversion source"))?;
    let schema = Arc::new(Schema::from(dataset.schema()));
    let version = dataset.version().version;
    let mut scanner = dataset.scan();
    scanner.batch_size(options.batch_rows);
    let stream = scanner
        .try_into_stream()
        .await
        .map_err(LanceError::lance("start conversion scan"))?
        .map_err(LanceError::lance("read conversion batch"));
    Ok(OpenedSource {
        schema,
        version: Some(version),
        batches: SourceBatches::Lance(Box::pin(stream)),
    })
}

fn lance_source(root: &Path, source: &Path) -> Result<PathBuf> {
    let candidate = if source.is_absolute() {
        source.to_path_buf()
    } else {
        root.join(source)
    };
    let metadata = fs::symlink_metadata(&candidate)
        .map_err(|_| path_error(source, "the Lance dataset does not exist or cannot be read"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(path_error(
            source,
            "the Lance dataset must be a non-symlink directory",
        ));
    }
    let canonical = fs::canonicalize(&candidate)
        .map_err(|source| io_error("canonicalize", candidate.clone(), source))?;
    if !canonical.starts_with(root) {
        return Err(path_error(source, "the dataset escapes the approved root"));
    }
    validate_raw(&canonical)?;
    Ok(canonical)
}

enum Written {
    Published(PathBuf),
    Stopped(ConversionStatus),
}

#[allow(clippy::too_many_arguments)]
async fn write_file<F>(
    root: &Path,
    target: &Path,
    format: TransferFormat,
    source: OpenedSource,
    tap: &Arc<Mutex<Tap>>,
    counters: &Arc<TapCounters>,
    options: ConvertOptions,
    cancellation: &CancellationToken,
    progress: &mut F,
) -> Result<Written>
where
    F: FnMut(TransferProgress) + Send,
{
    let schema = source.schema.clone();
    let batches: BoxedBatches = match source.batches {
        SourceBatches::Lance(stream) => stream,
        SourceBatches::File(reader) => {
            Box::pin((*reader).into_async_stream(4, cancellation.clone(), "source"))
        }
    };
    let tapped = {
        let tap = tap.clone();
        let schema = schema.clone();
        batches.map(move |batch| {
            let batch = align(batch?, &schema)?;
            tap.lock().expect("conversion tap").observe(&batch)?;
            Ok(batch)
        })
    };
    let export_options = ExportOptions {
        // The tap enforces the conversion row limit, so the export itself must
        // never stop early and publish a truncated file.
        max_rows: u64::MAX,
        max_bytes: options.max_file_bytes,
        batch_rows: options.batch_rows,
        include_score_fields: true,
        ..ExportOptions::default()
    };
    let result = export_validated(
        root,
        target,
        format,
        schema,
        tapped,
        export_options,
        cancellation,
        |update| {
            progress(TransferProgress {
                phase: TransferPhase::Convert,
                ..update
            })
        },
    )
    .await;
    if counters.over_limit.load(Ordering::Relaxed) {
        return Ok(Written::Stopped(ConversionStatus::RowLimitReached));
    }
    let report = result?;
    Ok(match report.status {
        ExportStatus::Completed => Written::Published(
            report
                .path
                .ok_or_else(|| invalid("target", "export completed without an output path"))?,
        ),
        ExportStatus::ByteLimitReached => Written::Stopped(ConversionStatus::ByteLimitReached),
        ExportStatus::Cancelled => Written::Stopped(ConversionStatus::Cancelled),
        ExportStatus::RowLimitReached => Written::Stopped(ConversionStatus::RowLimitReached),
    })
}

async fn write_lance<F>(
    root: &Path,
    target: &Path,
    source: OpenedSource,
    tap: &Arc<Mutex<Tap>>,
    counters: &Arc<TapCounters>,
    cancellation: &CancellationToken,
    progress: &mut F,
) -> Result<Written>
where
    F: FnMut(TransferProgress) + Send,
{
    let SourceBatches::File(reader) = source.batches else {
        return Err(LanceError::unsupported(
            "convert Lance to Lance",
            "copying a dataset is not a format conversion",
        ));
    };
    let destination = output_path(root, target)?;
    if destination.extension().and_then(|value| value.to_str()) != Some("lance") {
        return Err(path_error(
            target,
            "a Lance dataset name must end in .lance",
        ));
    }
    let staging = StagingDirectory::reserve(&destination)?;
    let uri = sdk_path(&staging.path)
        .ok_or_else(|| path_error(target, "local paths must be valid UTF-8 for the Lance SDK"))?;

    let schema = source.schema.clone();
    let reader_stream = (*reader).into_async_stream(4, cancellation.clone(), "source");
    let tap_clone = tap.clone();
    let schema_clone = schema.clone();
    let cancel_clone = cancellation.clone();
    let tapped = reader_stream.map(move |item| {
        if cancel_clone.is_cancelled() {
            return Err(DataFusionError::External(Box::new(LanceError::Cancelled)));
        }
        let batch = item
            .and_then(|batch| align(batch, &schema_clone))
            .and_then(|batch| {
                tap_clone
                    .lock()
                    .expect("conversion tap")
                    .observe(&batch)
                    .map(|()| batch)
            })
            .map_err(|error| DataFusionError::External(Box::new(error)))?;
        Ok(batch)
    });
    let adapter: SendableRecordBatchStream =
        Box::pin(RecordBatchStreamAdapter::new(schema, tapped));
    let params = WriteParams {
        mode: WriteMode::Create,
        ..Default::default()
    };
    let builder = InsertBuilder::new(uri.as_str()).with_params(&params);
    let write = builder.execute_stream(adapter);
    futures::pin_mut!(write);
    let mut ticker = tokio::time::interval(Duration::from_millis(200));
    let result = loop {
        tokio::select! {
            result = &mut write => break result,
            _ = ticker.tick() => {
                let rows = counters.rows.load(Ordering::Relaxed);
                progress(TransferProgress {
                    phase: TransferPhase::Convert,
                    rows,
                    bytes: 0,
                    batches: 0,
                });
            }
        }
    };
    if counters.over_limit.load(Ordering::Relaxed) {
        return Ok(Written::Stopped(ConversionStatus::RowLimitReached));
    }
    if cancellation.is_cancelled() {
        return Ok(Written::Stopped(ConversionStatus::Cancelled));
    }
    let dataset = result.map_err(LanceError::lance("write converted Lance dataset"))?;
    drop(dataset);
    staging.publish(&destination)?;
    Ok(Written::Published(destination))
}

/// Readers may attach less metadata to batches than to the file schema; the
/// columns are the same, so batches are re-labelled with the declared schema.
fn align(batch: RecordBatch, schema: &SchemaRef) -> Result<RecordBatch> {
    if Arc::ptr_eq(batch.schema_ref(), schema) || batch.schema_ref() == schema {
        return Ok(batch);
    }
    RecordBatch::try_new(schema.clone(), batch.columns().to_vec())
        .map_err(arrow_error("align source batch with its schema"))
}

struct DataFusionReceiverStream {
    rx: mpsc::Receiver<std::result::Result<RecordBatch, DataFusionError>>,
}

impl Stream for DataFusionReceiverStream {
    type Item = std::result::Result<RecordBatch, DataFusionError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

struct Reopened {
    schema: SchemaRef,
    rows: u64,
    checksum: RowChecksum,
}

fn data_type_is_wide(data_type: &DataType) -> bool {
    match data_type {
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => true,
        DataType::FixedSizeBinary(len) => *len > WIDE_VECTOR_DIM_THRESHOLD,
        DataType::FixedSizeList(item, dim) => {
            *dim > WIDE_VECTOR_DIM_THRESHOLD || data_type_is_wide(item.data_type())
        }
        DataType::List(item)
        | DataType::LargeList(item)
        | DataType::ListView(item)
        | DataType::LargeListView(item) => data_type_is_wide(item.data_type()),
        DataType::Struct(fields) => fields.iter().any(|f| data_type_is_wide(f.data_type())),
        DataType::Map(entries, _) => data_type_is_wide(entries.data_type()),
        _ => false,
    }
}

fn reopen_hash_batch_rows(schema: &Schema, configured_batch_rows: usize) -> usize {
    if schema
        .fields()
        .iter()
        .any(|field| data_type_is_wide(field.data_type()))
    {
        configured_batch_rows
    } else {
        configured_batch_rows.max(REOPEN_HASH_MIN_BATCH_ROWS)
    }
}

async fn reopen_and_validate(
    output: &Path,
    format: DatasetFormat,
    source_schema: &Schema,
    options: ConvertOptions,
    cancellation: &CancellationToken,
    mut progress: impl FnMut(u64),
) -> Result<Reopened> {
    if cancellation.is_cancelled() {
        return Err(LanceError::Cancelled);
    }
    if options.validation == ConvertValidationMode::MetadataOnly {
        let (schema, rows) = reopen_metadata_only(output, format, cancellation).await?;
        progress(rows);
        return Ok(Reopened {
            schema,
            rows,
            checksum: RowChecksum::Unavailable(
                "row checksum validation was skipped (metadata-only mode)".to_owned(),
            ),
        });
    }

    let hash_batch_rows = reopen_hash_batch_rows(source_schema, options.batch_rows);
    let (schema, mut batches): (SchemaRef, BoxedBatches) = match format.file_format() {
        Some(file_format) => {
            let read_options = ImportInspectionOptions {
                batch_rows: hash_batch_rows,
                max_file_bytes: MAX_TRANSFER_FILE_BYTES,
                ..Default::default()
            };
            let (schema, reader) =
                SourceReader::open_with_schema(output, file_format, hash_batch_rows, read_options)?;
            (
                schema,
                Box::pin(reader.into_async_stream(4, cancellation.clone(), "output")),
            )
        }
        None => {
            let uri = sdk_path(output).ok_or_else(|| {
                path_error(output, "local paths must be valid UTF-8 for the Lance SDK")
            })?;
            let dataset = Dataset::open(&uri)
                .await
                .map_err(LanceError::lance("reopen converted dataset"))?;
            let schema = Arc::new(Schema::from(dataset.schema()));
            let mut scanner = dataset.scan();
            scanner.batch_size(hash_batch_rows);
            let stream = scanner
                .try_into_stream()
                .await
                .map_err(LanceError::lance("scan converted dataset"))?
                .map_err(LanceError::lance("read converted batch"));
            (schema, Box::pin(stream))
        }
    };
    let mut hasher = RowHasher::new(&schema);
    let mut rows = 0_u64;
    let mut last_progress = Instant::now();
    loop {
        if cancellation.is_cancelled() {
            return Err(LanceError::Cancelled);
        }
        let next = tokio::select! {
            _ = cancellation.cancelled() => return Err(LanceError::Cancelled),
            next = batches.next() => next,
        };
        let Some(batch) = next else {
            break;
        };
        let batch = batch?;
        hasher.update(&batch)?;
        rows += batch.num_rows() as u64;
        if last_progress.elapsed() >= VALIDATE_PROGRESS_INTERVAL {
            progress(rows);
            last_progress = Instant::now();
        }
    }
    progress(rows);
    Ok(Reopened {
        schema,
        rows,
        checksum: hasher.finish(),
    })
}

async fn reopen_metadata_only(
    output: &Path,
    format: DatasetFormat,
    cancellation: &CancellationToken,
) -> Result<(SchemaRef, u64)> {
    match format {
        DatasetFormat::Parquet => {
            let path = output.to_path_buf();
            tokio::task::spawn_blocking(move || {
                let file = File::open(&path)
                    .map_err(|source| io_error("reopen Parquet output", path.clone(), source))?;
                let builder = ParquetRecordBatchReaderBuilder::try_new(file)
                    .map_err(parquet_error("read Parquet output metadata"))?;
                let schema = builder.schema().clone();
                let rows =
                    u64::try_from(builder.metadata().file_metadata().num_rows()).unwrap_or(0);
                Ok((schema, rows))
            })
            .await
            .map_err(|error| invalid("output", format!("metadata validation failed: {error}")))?
        }
        DatasetFormat::ArrowIpc => {
            let path = output.to_path_buf();
            let cancel = cancellation.clone();
            tokio::task::spawn_blocking(move || {
                let file = File::open(&path)
                    .map_err(|source| io_error("reopen Arrow IPC output", path.clone(), source))?;
                let reader = arrow_ipc::reader::FileReader::try_new(
                    BufReader::with_capacity(TRANSFER_IO_BUFFER_BYTES, file),
                    None,
                )
                .map_err(arrow_error("read Arrow IPC output metadata"))?;
                let schema = reader.schema();
                let mut rows = 0_u64;
                for batch in reader {
                    if cancel.is_cancelled() {
                        return Err(LanceError::Cancelled);
                    }
                    let batch = batch.map_err(arrow_error("count Arrow IPC output rows"))?;
                    rows += batch.num_rows() as u64;
                }
                Ok((schema, rows))
            })
            .await
            .map_err(|error| invalid("output", format!("metadata validation failed: {error}")))?
        }
        DatasetFormat::Lance => {
            let uri = sdk_path(output).ok_or_else(|| {
                path_error(output, "local paths must be valid UTF-8 for the Lance SDK")
            })?;
            let dataset = Dataset::open(&uri)
                .await
                .map_err(LanceError::lance("reopen converted dataset"))?;
            let schema = Arc::new(Schema::from(dataset.schema()));
            let rows = dataset
                .count_rows(None)
                .await
                .map_err(LanceError::lance("count converted dataset rows"))?
                as u64;
            Ok((schema, rows))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_schema::{DataType, Field, Fields, Schema};

    use super::{REOPEN_HASH_MIN_BATCH_ROWS, reopen_hash_batch_rows};

    #[test]
    fn reopen_hash_batch_rows_caps_wide_schemas() {
        let narrow = Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
            Field::new(
                "small_vec",
                DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 128),
                true,
            ),
        ]);
        assert_eq!(
            reopen_hash_batch_rows(&narrow, 1024),
            REOPEN_HASH_MIN_BATCH_ROWS
        );

        let with_binary = Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("blob", DataType::Binary, true),
        ]);
        assert_eq!(reopen_hash_batch_rows(&with_binary, 1024), 1024);

        let with_large_binary = Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("blob", DataType::LargeBinary, true),
        ]);
        assert_eq!(reopen_hash_batch_rows(&with_large_binary, 1024), 1024);

        let with_wide_vec = Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new(
                "nested",
                DataType::Struct(Fields::from(vec![Field::new(
                    "emb",
                    DataType::FixedSizeList(
                        Arc::new(Field::new("item", DataType::Float32, true)),
                        256,
                    ),
                    true,
                )])),
                true,
            ),
        ]);
        assert_eq!(reopen_hash_batch_rows(&with_wide_vec, 1024), 1024);
    }
}
