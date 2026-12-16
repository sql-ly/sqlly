use std::fs::File;
use std::io::{BufReader, Seek, SeekFrom};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use arrow_array::RecordBatch;
use arrow_schema::SchemaRef;
use futures::Stream;
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::import::ImportInspectionOptions;
use super::io::TRANSFER_IO_BUFFER_BYTES;
use super::{TransferFormat, arrow_error, invalid, io_error, parquet_error};
use crate::error::Result;

pub(super) struct SourceReader {
    inner: SourceReaderInner,
    pending_skip: u64,
}

enum SourceReaderInner {
    Csv(Box<arrow_csv::Reader<BufReader<File>>>),
    Json(arrow_json::Reader<BufReader<File>>),
    Ipc(arrow_ipc::reader::FileReader<BufReader<File>>),
    Parquet(parquet::arrow::arrow_reader::ParquetRecordBatchReader),
}

impl SourceReader {
    /// Opens a transfer input with optional top-level column projection pushdown
    /// and row skipping. For Parquet, skipped row groups and intra-row-group
    /// offsets are pushed directly into the reader so skipped pages are never
    /// decoded.
    pub(super) fn open_configured(
        path: &Path,
        format: TransferFormat,
        schema: SchemaRef,
        batch_rows: usize,
        options: ImportInspectionOptions,
        projection: Option<&[usize]>,
        skip_rows: u64,
    ) -> Result<Self> {
        let file = File::open(path)
            .map_err(|source| io_error("open transfer input", path.to_path_buf(), source))?;
        match format {
            TransferFormat::Csv => {
                let mut builder = arrow_csv::ReaderBuilder::new(schema)
                    .with_header(options.csv_has_header)
                    .with_delimiter(options.csv_delimiter)
                    .with_batch_size(batch_rows);
                if let Some(indices) = projection {
                    builder = builder.with_projection(indices.to_vec());
                }
                let reader = builder
                    .build(BufReader::with_capacity(TRANSFER_IO_BUFFER_BYTES, file))
                    .map_err(arrow_error("create CSV reader"))?;
                Ok(Self {
                    inner: SourceReaderInner::Csv(Box::new(reader)),
                    pending_skip: skip_rows,
                })
            }
            TransferFormat::JsonLines => {
                // `with_strict_mode(true)` rejects JSON keys absent from the schema,
                // so JSONL decodes the full schema and projects downstream.
                let reader = arrow_json::ReaderBuilder::new(schema)
                    .with_batch_size(batch_rows)
                    .with_strict_mode(true)
                    .build(BufReader::with_capacity(TRANSFER_IO_BUFFER_BYTES, file))
                    .map_err(arrow_error("create JSON Lines reader"))?;
                Ok(Self {
                    inner: SourceReaderInner::Json(reader),
                    pending_skip: skip_rows,
                })
            }
            TransferFormat::ArrowIpc => {
                let reader = arrow_ipc::reader::FileReader::try_new(
                    BufReader::with_capacity(TRANSFER_IO_BUFFER_BYTES, file),
                    projection.map(|indices| indices.to_vec()),
                )
                .map_err(arrow_error("create Arrow IPC reader"))?;
                Ok(Self {
                    inner: SourceReaderInner::Ipc(reader),
                    pending_skip: skip_rows,
                })
            }
            TransferFormat::Parquet => {
                let mut builder = ParquetRecordBatchReaderBuilder::try_new(file)
                    .map_err(parquet_error("open Parquet input"))?
                    .with_batch_size(batch_rows);
                if let Some(indices) = projection {
                    let mask =
                        ProjectionMask::roots(builder.parquet_schema(), indices.iter().copied());
                    builder = builder.with_projection(mask);
                }
                let remaining_skip = if skip_rows > 0 {
                    let (row_groups, offset) = parquet_skip_plan(builder.metadata(), skip_rows);
                    builder = builder.with_row_groups(row_groups);
                    if let Ok(offset_usize) = usize::try_from(offset) {
                        if offset_usize > 0 {
                            builder = builder.with_offset(offset_usize);
                        }
                        0
                    } else {
                        offset
                    }
                } else {
                    0
                };
                let reader = builder
                    .build()
                    .map_err(parquet_error("build Parquet reader"))?;
                Ok(Self {
                    inner: SourceReaderInner::Parquet(reader),
                    pending_skip: remaining_skip,
                })
            }
        }
    }

    /// Opens the input file once, reading or inferring its schema and returning
    /// a ready reader positioned at the first batch. Parquet and Arrow IPC parse
    /// their footer only once; CSV and JSONL infer from a single 256 KiB
    /// `BufReader` and rewind it to offset 0.
    pub(super) fn open_with_schema(
        path: &Path,
        format: TransferFormat,
        batch_rows: usize,
        options: ImportInspectionOptions,
    ) -> Result<(SchemaRef, Self)> {
        let file = File::open(path)
            .map_err(|source| io_error("open transfer input", path.to_path_buf(), source))?;
        match format {
            TransferFormat::Csv => {
                let mut reader = BufReader::with_capacity(TRANSFER_IO_BUFFER_BYTES, file);
                let (schema, _) = arrow_csv::reader::Format::default()
                    .with_header(options.csv_has_header)
                    .with_delimiter(options.csv_delimiter)
                    .infer_schema(&mut reader, Some(options.sample_rows))
                    .map_err(arrow_error("infer CSV schema"))?;
                let schema = Arc::new(schema);
                reader
                    .seek(SeekFrom::Start(0))
                    .map_err(|source| io_error("rewind CSV input", path.to_path_buf(), source))?;
                let csv = arrow_csv::ReaderBuilder::new(schema.clone())
                    .with_header(options.csv_has_header)
                    .with_delimiter(options.csv_delimiter)
                    .with_batch_size(batch_rows)
                    .build(reader)
                    .map_err(arrow_error("create CSV reader"))?;
                Ok((
                    schema,
                    Self {
                        inner: SourceReaderInner::Csv(Box::new(csv)),
                        pending_skip: 0,
                    },
                ))
            }
            TransferFormat::JsonLines => {
                let mut reader = BufReader::with_capacity(TRANSFER_IO_BUFFER_BYTES, file);
                let (schema, _) =
                    arrow_json::reader::infer_json_schema(&mut reader, Some(options.sample_rows))
                        .map_err(arrow_error("infer JSON Lines schema"))?;
                let schema = Arc::new(schema);
                reader.seek(SeekFrom::Start(0)).map_err(|source| {
                    io_error("rewind JSON Lines input", path.to_path_buf(), source)
                })?;
                let json = arrow_json::ReaderBuilder::new(schema.clone())
                    .with_batch_size(batch_rows)
                    .with_strict_mode(true)
                    .build(reader)
                    .map_err(arrow_error("create JSON Lines reader"))?;
                Ok((
                    schema,
                    Self {
                        inner: SourceReaderInner::Json(json),
                        pending_skip: 0,
                    },
                ))
            }
            TransferFormat::ArrowIpc => {
                let ipc = arrow_ipc::reader::FileReader::try_new(
                    BufReader::with_capacity(TRANSFER_IO_BUFFER_BYTES, file),
                    None,
                )
                .map_err(arrow_error("create Arrow IPC reader"))?;
                let schema = ipc.schema();
                Ok((
                    schema,
                    Self {
                        inner: SourceReaderInner::Ipc(ipc),
                        pending_skip: 0,
                    },
                ))
            }
            TransferFormat::Parquet => {
                let builder = ParquetRecordBatchReaderBuilder::try_new(file)
                    .map_err(parquet_error("open Parquet input"))?
                    .with_batch_size(batch_rows);
                let schema = builder.schema().clone();
                let reader = builder
                    .build()
                    .map_err(parquet_error("build Parquet reader"))?;
                Ok((
                    schema,
                    Self {
                        inner: SourceReaderInner::Parquet(reader),
                        pending_skip: 0,
                    },
                ))
            }
        }
    }

    pub(super) fn next(&mut self) -> std::result::Result<Option<RecordBatch>, String> {
        loop {
            let batch = match &mut self.inner {
                SourceReaderInner::Csv(reader) => reader
                    .next()
                    .transpose()
                    .map_err(|error| error.to_string())?,
                SourceReaderInner::Json(reader) => reader
                    .next()
                    .transpose()
                    .map_err(|error| error.to_string())?,
                SourceReaderInner::Ipc(reader) => reader
                    .next()
                    .transpose()
                    .map_err(|error| error.to_string())?,
                SourceReaderInner::Parquet(reader) => reader
                    .next()
                    .transpose()
                    .map_err(|error| error.to_string())?,
            };
            let Some(batch) = batch else {
                return Ok(None);
            };
            if self.pending_skip > 0 {
                let rows = batch.num_rows() as u64;
                if self.pending_skip >= rows {
                    self.pending_skip -= rows;
                    continue;
                }
                let skipped = self.pending_skip as usize;
                self.pending_skip = 0;
                return Ok(Some(batch.slice(skipped, batch.num_rows() - skipped)));
            }
            return Ok(Some(batch));
        }
    }

    /// Streams decoded batches from a single `spawn_blocking` producer task
    /// through a bounded channel so synchronous disk reads and decoding never
    /// run on Tokio worker threads.
    pub(super) fn into_async_stream(
        mut self,
        buffer: usize,
        cancellation: CancellationToken,
        error_parameter: &'static str,
    ) -> ReaderStream {
        let (tx, rx) = mpsc::channel(buffer.max(1));
        tokio::task::spawn_blocking(move || {
            loop {
                if cancellation.is_cancelled() {
                    break;
                }
                match self.next() {
                    Ok(Some(batch)) => {
                        if tx.blocking_send(Ok(batch)).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(message) => {
                        let _ = tx.blocking_send(Err(invalid(error_parameter, message)));
                        break;
                    }
                }
            }
        });
        ReaderStream { rx }
    }
}

fn parquet_skip_plan(
    metadata: &parquet::file::metadata::ParquetMetaData,
    skip_rows: u64,
) -> (Vec<usize>, u64) {
    let mut skipped = 0_u64;
    let mut groups = Vec::new();
    let mut offset = 0_u64;
    for (index, row_group) in metadata.row_groups().iter().enumerate() {
        let rows = u64::try_from(row_group.num_rows()).unwrap_or(0);
        if groups.is_empty() && skipped.saturating_add(rows) <= skip_rows {
            skipped = skipped.saturating_add(rows);
            continue;
        }
        if groups.is_empty() {
            offset = skip_rows.saturating_sub(skipped);
        }
        groups.push(index);
    }
    (groups, offset)
}

pub(super) struct ReaderStream {
    rx: mpsc::Receiver<Result<RecordBatch>>,
}

impl Stream for ReaderStream {
    type Item = Result<RecordBatch>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}
