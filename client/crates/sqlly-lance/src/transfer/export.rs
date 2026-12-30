use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::builder::LargeStringBuilder;
use arrow_array::cast::AsArray;
use arrow_array::types::Float64Type;
use arrow_array::{
    Array, ArrayRef, BinaryArray, BinaryViewArray, FixedSizeBinaryArray, LargeBinaryArray,
    RecordBatch,
};
use arrow_json::writer::{EncoderOptions, make_encoder};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use futures::{Stream, StreamExt};
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::properties::WriterProperties;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::io::{BoundedBufWriter, TemporaryOutput, WriterState};
use super::paths::output_path;
use super::schema::validate_schema;
use super::validation::validate_export_options;
use super::{
    DEFAULT_TRANSFER_BATCH_ROWS, DEFAULT_TRANSFER_MAX_BYTES, DEFAULT_TRANSFER_MAX_ROWS,
    TransferFormat, TransferPhase, TransferProgress, TransferWarning, arrow_error, invalid,
    parquet_error,
};
use crate::error::{LanceError, Result};

/// Minimum Parquet row-group row count so small streaming batch sizes do not
/// produce tiny, poorly-compressed row groups.
const MIN_PARQUET_ROW_GROUP_ROWS: usize = 65_536;
/// Upper bound on in-memory Parquet row-group bytes before forcing a flush,
/// preventing wide vector or binary tables from buffering gigabytes in RAM.
const MAX_PARQUET_ROW_GROUP_BYTES: usize = 64 * 1024 * 1024;

/// Compression codec for Parquet exports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParquetCompression {
    #[default]
    Zstd,
    Snappy,
    Uncompressed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportOptions {
    pub max_rows: u64,
    pub max_bytes: u64,
    pub batch_rows: usize,
    /// Keep search score columns (see [`SCORE_FIELD_NAMES`]) in the output.
    /// When false they are dropped and listed in
    /// [`ExportReport::omitted_columns`].
    pub include_score_fields: bool,
    /// Compression codec used when writing Parquet files.
    pub parquet_compression: ParquetCompression,
}

/// Top-level columns that Lance and LanceDB add to search results.
pub const SCORE_FIELD_NAMES: [&str; 3] = ["_distance", "_score", "_relevance_score"];

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            max_rows: DEFAULT_TRANSFER_MAX_ROWS,
            max_bytes: DEFAULT_TRANSFER_MAX_BYTES,
            batch_rows: DEFAULT_TRANSFER_BATCH_ROWS,
            include_score_fields: true,
            parquet_compression: ParquetCompression::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportStatus {
    Completed,
    RowLimitReached,
    ByteLimitReached,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportReport {
    pub status: ExportStatus,
    pub format: TransferFormat,
    pub path: Option<PathBuf>,
    pub rows: u64,
    pub bytes: u64,
    pub batches: u64,
    /// Score columns removed because `include_score_fields` was false.
    pub omitted_columns: Vec<String>,
    pub warnings: Vec<TransferWarning>,
}

impl ExportReport {
    pub fn is_complete(&self) -> bool {
        self.status == ExportStatus::Completed
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn export_batches<S, F>(
    root: impl AsRef<Path>,
    path: impl AsRef<Path>,
    format: TransferFormat,
    schema: SchemaRef,
    batches: S,
    options: ExportOptions,
    cancellation: &CancellationToken,
    progress: F,
) -> Result<ExportReport>
where
    S: Stream<Item = Result<RecordBatch>> + Send,
    F: FnMut(TransferProgress) + Send,
{
    validate_export_options(options)?;
    export_validated(
        root.as_ref(),
        path.as_ref(),
        format,
        schema,
        batches,
        options,
        cancellation,
        progress,
    )
    .await
}

enum ExportMsg {
    Batch(RecordBatch),
    Finish,
}

enum WriterOutcome {
    Persisted { rows: u64, batches: u64, bytes: u64 },
    ByteLimitReached { rows: u64, batches: u64, bytes: u64 },
    Cancelled { rows: u64, batches: u64, bytes: u64 },
    Aborted { rows: u64, batches: u64, bytes: u64 },
    Error(LanceError),
}

/// [`export_batches`] after option validation. Conversions call this directly
/// with `max_rows = u64::MAX` because they bound rows themselves.
#[allow(clippy::too_many_arguments)]
pub(super) async fn export_validated<S, F>(
    root: &Path,
    path: &Path,
    format: TransferFormat,
    schema: SchemaRef,
    batches: S,
    options: ExportOptions,
    cancellation: &CancellationToken,
    mut progress: F,
) -> Result<ExportReport>
where
    S: Stream<Item = Result<RecordBatch>> + Send,
    F: FnMut(TransferProgress) + Send,
{
    validate_schema(&schema, "schema")?;
    let projection = ScoreProjection::new(&schema, options.include_score_fields)?;
    let output_schema = projection.schema.clone();
    let destination = output_path(root, path)?;
    let mut temporary = TemporaryOutput::create(&destination)?;
    let sink = BoundedBufWriter::new(temporary.take_file(), options.max_bytes);
    let state = sink.state.clone();

    let (tx, rx) = mpsc::channel::<ExportMsg>(4);
    let writer_destination = destination.clone();
    let writer_schema = output_schema.clone();
    let writer_cancel = cancellation.clone();
    let writer_handle = tokio::task::spawn_blocking(move || {
        run_export_writer(
            rx,
            format,
            writer_schema,
            sink,
            temporary,
            writer_destination,
            options,
            writer_cancel,
        )
    });

    futures::pin_mut!(batches);
    let mut producer_status = ExportStatus::Completed;
    let mut producer_rows = 0_u64;
    let mut producer_batches = 0_u64;
    let mut upstream_error: Option<LanceError> = None;
    let mut writer_stopped_early = false;

    loop {
        if cancellation.is_cancelled() {
            producer_status = ExportStatus::Cancelled;
            break;
        }
        if producer_rows >= options.max_rows {
            producer_status = ExportStatus::RowLimitReached;
            break;
        }
        let next = tokio::select! {
            _ = cancellation.cancelled() => {
                producer_status = ExportStatus::Cancelled;
                break;
            }
            next = batches.next() => next,
        };
        let Some(batch) = next else {
            break;
        };
        let batch = match batch {
            Ok(batch) => batch,
            Err(error) => {
                upstream_error = Some(error);
                break;
            }
        };
        if !Arc::ptr_eq(batch.schema_ref(), &schema) && batch.schema() != schema {
            upstream_error = Some(invalid(
                "batches",
                "every exported batch must exactly match the declared schema",
            ));
            break;
        }
        let batch = match projection.apply(batch) {
            Ok(batch) => batch,
            Err(error) => {
                upstream_error = Some(error);
                break;
            }
        };
        let mut offset = 0;
        let num_rows = batch.num_rows();
        while offset < num_rows {
            if cancellation.is_cancelled() {
                producer_status = ExportStatus::Cancelled;
                break;
            }
            if producer_rows >= options.max_rows {
                producer_status = ExportStatus::RowLimitReached;
                break;
            }
            let remaining_rows = usize::try_from(options.max_rows - producer_rows)
                .unwrap_or(usize::MAX)
                .max(1);
            let take = (num_rows - offset)
                .min(options.batch_rows)
                .min(remaining_rows);
            let chunk = if offset == 0 && take == num_rows {
                batch.clone()
            } else {
                batch.slice(offset, take)
            };
            let sent = tokio::select! {
                _ = cancellation.cancelled() => {
                    producer_status = ExportStatus::Cancelled;
                    break;
                }
                result = tx.send(ExportMsg::Batch(chunk)) => result,
            };
            if sent.is_err() {
                writer_stopped_early = true;
                break;
            }
            producer_rows += take as u64;
            producer_batches += 1;
            offset += take;
            progress(TransferProgress {
                phase: TransferPhase::Export,
                rows: producer_rows,
                bytes: state.bytes(),
                batches: producer_batches,
            });
            if offset < num_rows && producer_rows >= options.max_rows {
                producer_status = ExportStatus::RowLimitReached;
                break;
            }
        }
        if upstream_error.is_some()
            || writer_stopped_early
            || producer_status != ExportStatus::Completed
        {
            break;
        }
    }

    if upstream_error.is_none()
        && !writer_stopped_early
        && producer_status != ExportStatus::Cancelled
    {
        let _ = tx.send(ExportMsg::Finish).await;
    }
    drop(tx);

    let outcome = writer_handle
        .await
        .map_err(|error| invalid("export", format!("export writer task failed: {error}")))?;

    if let Some(error) = upstream_error {
        return Err(error);
    }

    let make_report = |status, path, rows, bytes, batches| ExportReport {
        status,
        format,
        path,
        rows,
        bytes,
        batches,
        omitted_columns: projection.omitted.clone(),
        warnings: export_warnings(format),
    };

    match outcome {
        WriterOutcome::Persisted {
            rows,
            batches,
            bytes,
        } => {
            let report = make_report(producer_status, Some(destination), rows, bytes, batches);
            progress(TransferProgress {
                phase: TransferPhase::Export,
                rows: report.rows,
                bytes: report.bytes,
                batches: report.batches,
            });
            Ok(report)
        }
        WriterOutcome::ByteLimitReached {
            rows,
            batches,
            bytes,
        } => {
            let report = make_report(ExportStatus::ByteLimitReached, None, rows, bytes, batches);
            progress(TransferProgress {
                phase: TransferPhase::Export,
                rows: report.rows,
                bytes: report.bytes,
                batches: report.batches,
            });
            Ok(report)
        }
        WriterOutcome::Cancelled {
            rows,
            batches,
            bytes,
        }
        | WriterOutcome::Aborted {
            rows,
            batches,
            bytes,
        } => {
            let status =
                if producer_status == ExportStatus::Cancelled || cancellation.is_cancelled() {
                    ExportStatus::Cancelled
                } else if state.limit_exceeded() {
                    ExportStatus::ByteLimitReached
                } else {
                    producer_status
                };
            let report = make_report(status, None, rows, bytes, batches);
            progress(TransferProgress {
                phase: TransferPhase::Export,
                rows: report.rows,
                bytes: report.bytes,
                batches: report.batches,
            });
            Ok(report)
        }
        WriterOutcome::Error(error) => {
            if state.limit_exceeded() {
                let report = make_report(
                    ExportStatus::ByteLimitReached,
                    None,
                    producer_rows,
                    state.bytes(),
                    producer_batches,
                );
                progress(TransferProgress {
                    phase: TransferPhase::Export,
                    rows: report.rows,
                    bytes: report.bytes,
                    batches: report.batches,
                });
                Ok(report)
            } else {
                Err(error)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_export_writer(
    mut rx: mpsc::Receiver<ExportMsg>,
    format: TransferFormat,
    output_schema: SchemaRef,
    sink: BoundedBufWriter,
    mut temporary: TemporaryOutput,
    destination: PathBuf,
    options: ExportOptions,
    cancellation: CancellationToken,
) -> WriterOutcome {
    let state: Arc<WriterState> = sink.state.clone();
    let mut writer = match ExportWriter::new(
        format,
        output_schema.clone(),
        sink,
        options.batch_rows,
        options.max_bytes,
        options.parquet_compression,
    ) {
        Ok(writer) => writer,
        Err(error) => {
            return if state.limit_exceeded() {
                WriterOutcome::ByteLimitReached {
                    rows: 0,
                    batches: 0,
                    bytes: state.bytes(),
                }
            } else {
                WriterOutcome::Error(error)
            };
        }
    };
    let mut rows = 0_u64;
    let mut batches = 0_u64;
    let mut wrote_any_batch = false;

    while let Some(msg) = rx.blocking_recv() {
        match msg {
            ExportMsg::Batch(chunk) => {
                if cancellation.is_cancelled() {
                    drop(writer);
                    drop(temporary);
                    return WriterOutcome::Cancelled {
                        rows,
                        batches,
                        bytes: state.bytes(),
                    };
                }
                if let Err(error) = writer.write(&chunk) {
                    drop(writer);
                    drop(temporary);
                    return if state.limit_exceeded() {
                        WriterOutcome::ByteLimitReached {
                            rows,
                            batches,
                            bytes: state.bytes(),
                        }
                    } else {
                        WriterOutcome::Error(error)
                    };
                }
                wrote_any_batch = true;
                rows += chunk.num_rows() as u64;
                batches += 1;
            }
            ExportMsg::Finish => {
                if cancellation.is_cancelled() {
                    drop(writer);
                    drop(temporary);
                    return WriterOutcome::Cancelled {
                        rows,
                        batches,
                        bytes: state.bytes(),
                    };
                }
                if format == TransferFormat::Csv && !wrote_any_batch {
                    let empty = RecordBatch::new_empty(output_schema);
                    if let Err(error) = writer.write(&empty) {
                        drop(writer);
                        drop(temporary);
                        return if state.limit_exceeded() {
                            WriterOutcome::ByteLimitReached {
                                rows,
                                batches,
                                bytes: state.bytes(),
                            }
                        } else {
                            WriterOutcome::Error(error)
                        };
                    }
                }
                let sink = match writer.finish() {
                    Ok(sink) => sink,
                    Err(error) => {
                        drop(temporary);
                        return if state.limit_exceeded() {
                            WriterOutcome::ByteLimitReached {
                                rows,
                                batches,
                                bytes: state.bytes(),
                            }
                        } else {
                            WriterOutcome::Error(error)
                        };
                    }
                };
                let bytes = state.bytes();
                if state.limit_exceeded() {
                    drop(sink);
                    drop(temporary);
                    return WriterOutcome::ByteLimitReached {
                        rows,
                        batches,
                        bytes,
                    };
                }
                let file = match sink.into_flushed_file(&temporary.path) {
                    Ok(file) => file,
                    Err(error) => {
                        drop(temporary);
                        return WriterOutcome::Error(error);
                    }
                };
                if let Err(error) = temporary.persist_file(file, &destination) {
                    drop(temporary);
                    return WriterOutcome::Error(error);
                }
                return WriterOutcome::Persisted {
                    rows,
                    batches,
                    bytes,
                };
            }
        }
    }

    // Channel closed without Finish (cancelled or upstream error).
    drop(writer);
    drop(temporary);
    WriterOutcome::Aborted {
        rows,
        batches,
        bytes: state.bytes(),
    }
}

/// Column selection applied to every exported batch when score fields are
/// excluded. With nothing to drop it passes batches through untouched.
struct ScoreProjection {
    schema: SchemaRef,
    indices: Option<Vec<usize>>,
    omitted: Vec<String>,
}

impl ScoreProjection {
    fn new(schema: &SchemaRef, include_score_fields: bool) -> Result<Self> {
        let omitted = if include_score_fields {
            Vec::new()
        } else {
            schema
                .fields()
                .iter()
                .filter(|field| SCORE_FIELD_NAMES.contains(&field.name().as_str()))
                .map(|field| field.name().clone())
                .collect::<Vec<_>>()
        };
        if omitted.is_empty() {
            return Ok(Self {
                schema: schema.clone(),
                indices: None,
                omitted,
            });
        }
        let indices = schema
            .fields()
            .iter()
            .enumerate()
            .filter(|(_, field)| !omitted.contains(field.name()))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        if indices.is_empty() {
            return Err(invalid(
                "include_score_fields",
                "excluding score fields would leave no columns to export",
            ));
        }
        let projected = schema
            .project(&indices)
            .map_err(arrow_error("drop score columns from export schema"))?;
        Ok(Self {
            schema: Arc::new(projected),
            indices: Some(indices),
            omitted,
        })
    }

    fn apply(&self, batch: RecordBatch) -> Result<RecordBatch> {
        match &self.indices {
            None => Ok(batch),
            Some(indices) => batch
                .project(indices)
                .map_err(arrow_error("drop score columns from export batch")),
        }
    }
}

fn export_warnings(format: TransferFormat) -> Vec<TransferWarning> {
    if format == TransferFormat::Csv {
        vec![TransferWarning::csv_lossy()]
    } else {
        Vec::new()
    }
}

enum ExportWriter {
    Csv {
        writer: arrow_csv::Writer<BoundedBufWriter>,
        adapter: CsvAdapter,
    },
    Json(arrow_json::LineDelimitedWriter<BoundedBufWriter>),
    Ipc(arrow_ipc::writer::FileWriter<BoundedBufWriter>),
    Parquet {
        writer: ArrowWriter<BoundedBufWriter>,
        flush_bytes: usize,
    },
}

impl ExportWriter {
    fn new(
        format: TransferFormat,
        schema: SchemaRef,
        sink: BoundedBufWriter,
        batch_rows: usize,
        max_bytes: u64,
        parquet_compression: ParquetCompression,
    ) -> Result<Self> {
        match format {
            TransferFormat::Csv => Ok(Self::Csv {
                writer: arrow_csv::WriterBuilder::new().build(sink),
                adapter: CsvAdapter::new(&schema),
            }),
            TransferFormat::JsonLines => Ok(Self::Json(
                arrow_json::WriterBuilder::new()
                    .with_explicit_nulls(true)
                    .build::<_, arrow_json::writer::LineDelimited>(sink),
            )),
            TransferFormat::ArrowIpc => arrow_ipc::writer::FileWriter::try_new(sink, &schema)
                .map(Self::Ipc)
                .map_err(arrow_error("create Arrow IPC export")),
            TransferFormat::Parquet => {
                let compression = match parquet_compression {
                    ParquetCompression::Zstd => {
                        Compression::ZSTD(ZstdLevel::try_new(1).expect("zstd level 1 is valid"))
                    }
                    ParquetCompression::Snappy => Compression::SNAPPY,
                    ParquetCompression::Uncompressed => Compression::UNCOMPRESSED,
                };
                let properties = WriterProperties::builder()
                    .set_compression(compression)
                    .set_max_row_group_row_count(Some(batch_rows.max(MIN_PARQUET_ROW_GROUP_ROWS)))
                    .build();
                let flush_bytes = usize::try_from(max_bytes)
                    .unwrap_or(usize::MAX)
                    .clamp(1, MAX_PARQUET_ROW_GROUP_BYTES);
                ArrowWriter::try_new(sink, schema, Some(properties))
                    .map(|writer| Self::Parquet {
                        writer,
                        flush_bytes,
                    })
                    .map_err(parquet_error("create Parquet export"))
            }
        }
    }

    fn write(&mut self, batch: &RecordBatch) -> Result<()> {
        match self {
            Self::Csv { writer, adapter } => {
                if !adapter.needs_transform {
                    return writer.write(batch).map_err(arrow_error("write CSV export"));
                }
                let adapted = adapter.transform(batch)?;
                writer
                    .write(&adapted)
                    .map_err(arrow_error("write CSV export"))
            }
            Self::Json(writer) => writer
                .write(batch)
                .map_err(arrow_error("write JSON Lines export")),
            Self::Ipc(writer) => writer
                .write(batch)
                .map_err(arrow_error("write Arrow IPC export")),
            Self::Parquet {
                writer,
                flush_bytes,
            } => {
                writer
                    .write(batch)
                    .map_err(parquet_error("write Parquet export"))?;
                if writer.in_progress_size() >= *flush_bytes {
                    writer
                        .flush()
                        .map_err(parquet_error("flush Parquet export"))?;
                }
                Ok(())
            }
        }
    }

    fn finish(self) -> Result<BoundedBufWriter> {
        match self {
            Self::Csv { writer, .. } => Ok(writer.into_inner()),
            Self::Json(mut writer) => {
                writer
                    .finish()
                    .map_err(arrow_error("finish JSON Lines export"))?;
                Ok(writer.into_inner())
            }
            Self::Ipc(writer) => writer
                .into_inner()
                .map_err(arrow_error("finish Arrow IPC export")),
            Self::Parquet { writer, .. } => writer
                .into_inner()
                .map_err(parquet_error("finish Parquet export")),
        }
    }
}

#[derive(Clone, Copy)]
enum CsvColumnMode {
    PassThrough,
    JsonNested { estimated_width: usize },
    HexBinary,
}

/// Precomputed schema & reusable buffers for turning nested columns (JSON text)
/// and binary columns (lowercase hex) into CSV-compatible UTF-8 strings.
struct CsvAdapter {
    needs_transform: bool,
    target_schema: SchemaRef,
    modes: Vec<CsvColumnMode>,
    json_buf: Vec<u8>,
    hex_buf: String,
}

impl CsvAdapter {
    fn new(schema: &SchemaRef) -> Self {
        let mut needs_transform = false;
        let mut modes = Vec::with_capacity(schema.fields().len());
        let mut fields = Vec::with_capacity(schema.fields().len());
        for field in schema.fields() {
            let mode = match field.data_type() {
                DataType::FixedSizeList(_, dim) => {
                    needs_transform = true;
                    CsvColumnMode::JsonNested {
                        estimated_width: usize::try_from(*dim)
                            .unwrap_or(16)
                            .saturating_mul(10)
                            .max(16),
                    }
                }
                dt if dt.is_nested() => {
                    needs_transform = true;
                    CsvColumnMode::JsonNested {
                        estimated_width: 16,
                    }
                }
                DataType::Binary
                | DataType::LargeBinary
                | DataType::FixedSizeBinary(_)
                | DataType::BinaryView => {
                    needs_transform = true;
                    CsvColumnMode::HexBinary
                }
                _ => CsvColumnMode::PassThrough,
            };
            modes.push(mode);
            match mode {
                CsvColumnMode::PassThrough => fields.push(field.clone()),
                CsvColumnMode::JsonNested { .. } | CsvColumnMode::HexBinary => {
                    fields.push(Arc::new(
                        Field::new(field.name(), DataType::LargeUtf8, field.is_nullable())
                            .with_metadata(field.metadata().clone()),
                    ));
                }
            }
        }
        let target_schema = if needs_transform {
            Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()))
        } else {
            schema.clone()
        };
        Self {
            needs_transform,
            target_schema,
            modes,
            json_buf: Vec::new(),
            hex_buf: String::new(),
        }
    }

    fn transform(&mut self, batch: &RecordBatch) -> Result<RecordBatch> {
        let options = EncoderOptions::default();
        let schema = batch.schema();
        let mut columns: Vec<ArrayRef> = Vec::with_capacity(batch.num_columns());
        for ((mode, field), column) in self
            .modes
            .iter()
            .copied()
            .zip(schema.fields())
            .zip(batch.columns())
        {
            match mode {
                CsvColumnMode::PassThrough => columns.push(column.clone()),
                CsvColumnMode::JsonNested { estimated_width } => {
                    let mut encoder = make_encoder(field, column.as_ref(), &options)
                        .map_err(arrow_error("encode nested CSV cells as JSON"))?;
                    let mut text = LargeStringBuilder::with_capacity(
                        column.len(),
                        column.len().saturating_mul(estimated_width),
                    );
                    for row in 0..column.len() {
                        if encoder.is_null(row) {
                            text.append_null();
                            continue;
                        }
                        if let Some(vector) = non_finite_vector(column.as_ref(), row) {
                            text.append_value(vector);
                            continue;
                        }
                        self.json_buf.clear();
                        encoder.encode(row, &mut self.json_buf);
                        match std::str::from_utf8(&self.json_buf) {
                            Ok(s) => text.append_value(s),
                            Err(_) => text.append_value(String::from_utf8_lossy(&self.json_buf)),
                        }
                    }
                    columns.push(Arc::new(text.finish()));
                }
                CsvColumnMode::HexBinary => {
                    let encoded = encode_binary_column_hex(column.as_ref(), &mut self.hex_buf)?;
                    columns.push(encoded);
                }
            }
        }
        RecordBatch::try_new(self.target_schema.clone(), columns)
            .map_err(arrow_error("encode nested or binary CSV cells"))
    }
}

/// The text of a vector that holds NaN or an infinity. JSON has no word for
/// those, so the encoder writes them as null, and an import could not tell
/// that a number was there. These are the words Python's `json` uses.
fn non_finite_vector(column: &dyn Array, row: usize) -> Option<String> {
    let vector = column.as_fixed_size_list_opt()?.value(row);
    if !vector.data_type().is_floating() {
        return None;
    }
    let is_finite = |numbers: &ArrayRef| {
        let numbers = arrow::compute::cast(numbers, &DataType::Float64).ok()?;
        let numbers = numbers.as_primitive_opt::<Float64Type>()?;
        Some(numbers.iter().flatten().all(f64::is_finite))
    };
    if is_finite(&vector)? {
        return None;
    }
    // Numbers keep the shortest text of their own precision.
    let single = vector.data_type() != &DataType::Float64;
    let numbers = arrow::compute::cast(&vector, &DataType::Float64).ok()?;
    let words = numbers
        .as_primitive_opt::<Float64Type>()?
        .iter()
        .map(|number| match number {
            None => "null".to_owned(),
            Some(number) if number.is_nan() => "NaN".to_owned(),
            Some(f64::INFINITY) => "Infinity".to_owned(),
            Some(f64::NEG_INFINITY) => "-Infinity".to_owned(),
            Some(number) if single => (number as f32).to_string(),
            Some(number) => number.to_string(),
        })
        .collect::<Vec<_>>();
    Some(format!("[{}]", words.join(",")))
}

fn encode_binary_column_hex(column: &dyn Array, hex_buf: &mut String) -> Result<ArrayRef> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut append_bytes = |text: &mut LargeStringBuilder, bytes: &[u8]| {
        hex_buf.clear();
        hex_buf.reserve(bytes.len().saturating_mul(2));
        for &byte in bytes {
            hex_buf.push(HEX[(byte >> 4) as usize] as char);
            hex_buf.push(HEX[(byte & 0x0f) as usize] as char);
        }
        text.append_value(hex_buf.as_str());
    };
    let mut text = LargeStringBuilder::with_capacity(column.len(), column.len().saturating_mul(16));
    if let Some(array) = column.as_any().downcast_ref::<BinaryArray>() {
        for row in 0..array.len() {
            if array.is_null(row) {
                text.append_null();
            } else {
                append_bytes(&mut text, array.value(row));
            }
        }
    } else if let Some(array) = column.as_any().downcast_ref::<LargeBinaryArray>() {
        for row in 0..array.len() {
            if array.is_null(row) {
                text.append_null();
            } else {
                append_bytes(&mut text, array.value(row));
            }
        }
    } else if let Some(array) = column.as_any().downcast_ref::<FixedSizeBinaryArray>() {
        for row in 0..array.len() {
            if array.is_null(row) {
                text.append_null();
            } else {
                append_bytes(&mut text, array.value(row));
            }
        }
    } else if let Some(array) = column.as_any().downcast_ref::<BinaryViewArray>() {
        for row in 0..array.len() {
            if array.is_null(row) {
                text.append_null();
            } else {
                append_bytes(&mut text, array.value(row));
            }
        }
    } else {
        return Err(invalid(
            "schema",
            "binary column has an unexpected Arrow array type",
        ));
    }
    Ok(Arc::new(text.finish()))
}
