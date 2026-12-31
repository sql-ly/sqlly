//! The work behind the load wizard, off the UI thread: reading a file,
//! checking every value, and sending it. Nothing here words a message; the
//! view does.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Cursor, Write as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use sqlly_core::{ConnectionProfile, MaterializedResultSet};
use sqlly_engines::kusto::ingest::{IngestService, SendError, stream_csv};
use sqlly_kusto::RawTable;
use sqlly_kusto::ingest_plan::avro;
use sqlly_kusto::ingest_plan::commands::{ColumnSpec, load_tag};
use sqlly_kusto::ingest_plan::encode::{Encoder, Finding, NoteCounts, Target};
use sqlly_kusto::ingest_plan::queue::{
    QueueFailure, QueuedFile, Resources, read_failures, read_identity,
};
use sqlly_kusto::ingest_plan::reader::{Flow, ReadError, ReadOptions, for_each_record};
use sqlly_kusto::ingest_plan::route::{
    INLINE_BYTES, QUEUED_FILE_BYTES, Route, STREAM_REQUEST_BYTES,
};
use sqlly_kusto::ingest_plan::survey::{
    Survey, SurveyError, arrange, format_of, format_of_text, survey,
};
use sqlly_kusto::ingest_plan::{LoadReport, PieceResult, ScalarType, TextFormat};
use sqlly_kusto::mapping::{Mapping, MappingKind, path_to};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// A Parquet or Avro file is sent in one piece and held in memory for it.
pub const MAX_BINARY_BYTES: u64 = 500 * 1000 * 1000;

#[derive(Clone, Debug)]
pub enum Source {
    File(PathBuf),
    Pasted(Arc<str>),
}

/// What tells that a file is still the one that was checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    bytes: u64,
    modified: Option<SystemTime>,
}

impl Source {
    fn open(&self) -> std::io::Result<Box<dyn BufRead + Send>> {
        Ok(match self {
            Self::File(path) => Box::new(BufReader::with_capacity(
                256 * 1024,
                std::fs::File::open(path)?,
            )),
            Self::Pasted(text) => Box::new(Cursor::new(text.as_bytes().to_vec())),
        })
    }

    fn stamp(&self) -> std::io::Result<Stamp> {
        Ok(match self {
            Self::File(path) => {
                let meta = std::fs::metadata(path)?;
                Stamp {
                    bytes: meta.len(),
                    modified: meta.modified().ok(),
                }
            }
            Self::Pasted(text) => Stamp {
                bytes: text.len() as u64,
                modified: None,
            },
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryFormat {
    Parquet,
    Avro,
}

#[derive(Debug)]
pub enum Content {
    Text {
        options: ReadOptions,
        survey: Survey,
    },
    Binary {
        format: BinaryFormat,
        columns: Vec<ColumnSpec>,
    },
}

#[derive(Debug)]
pub struct Inspected {
    pub source: Source,
    pub content: Content,
    pub bytes: u64,
    stamp: Stamp,
}

impl Inspected {
    /// The file's columns, with the type each would get.
    pub fn columns(&self) -> Vec<ColumnSpec> {
        match &self.content {
            Content::Text { survey, .. } => survey
                .columns
                .iter()
                .map(|column| ColumnSpec {
                    name: column.name.clone(),
                    ty: column.inferred,
                })
                .collect(),
            Content::Binary { columns, .. } => columns.clone(),
        }
    }
}

#[derive(Debug)]
pub enum Problem {
    Read(ReadError),
    Empty,
    TooManyColumns,
    /// A `.xyz` file this cannot read.
    UnknownFormat,
    /// No Avro header, or one whose records have no fields.
    NotAvro,
    /// The Parquet reader's own words.
    Unreadable(String),
    TooLarge,
    /// The file is not the one that was read before.
    Changed,
}

impl From<ReadError> for Problem {
    fn from(error: ReadError) -> Self {
        Self::Read(error)
    }
}

impl From<std::io::Error> for Problem {
    fn from(error: std::io::Error) -> Self {
        Self::Read(ReadError::Io(error))
    }
}

/// How far a pass has come, in records.
pub type Progress = mpsc::UnboundedSender<u64>;

/// Read the whole source once. Blocking.
pub fn inspect(
    source: Source,
    has_header: bool,
    progress: &Progress,
    cancel: &CancellationToken,
) -> Result<Inspected, Problem> {
    let stamp = source.stamp()?;
    let content = match &source {
        Source::File(path) => {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if name.ends_with(".parquet") {
                Content::Binary {
                    format: BinaryFormat::Parquet,
                    columns: parquet_columns(path, cancel)?,
                }
            } else if name.ends_with(".avro") {
                Content::Binary {
                    format: BinaryFormat::Avro,
                    columns: avro::columns(source.open()?).map_err(|error| match error {
                        avro::AvroError::Io(error) => Problem::from(error),
                        _ => Problem::NotAvro,
                    })?,
                }
            } else {
                let format = format_of(&name).ok_or(Problem::UnknownFormat)?;
                read_text(&source, format, has_header, progress, cancel)?
            }
        }
        Source::Pasted(text) => {
            read_text(&source, format_of_text(text), has_header, progress, cancel)?
        }
    };
    if matches!(content, Content::Binary { .. }) && stamp.bytes > MAX_BINARY_BYTES {
        return Err(Problem::TooLarge);
    }
    if source.stamp()? != stamp {
        return Err(Problem::Changed);
    }
    Ok(Inspected {
        source,
        content,
        bytes: stamp.bytes,
        stamp,
    })
}

fn read_text(
    source: &Source,
    format: TextFormat,
    has_header: bool,
    progress: &Progress,
    cancel: &CancellationToken,
) -> Result<Content, Problem> {
    let options = ReadOptions { format, has_header };
    let survey = survey(source.open()?, options, |records| {
        let _ = progress.send(records);
        !cancel.is_cancelled()
    })
    .map_err(|error| match error {
        SurveyError::Read(error) => Problem::Read(error),
        SurveyError::Empty => Problem::Empty,
        SurveyError::TooManyColumns => Problem::TooManyColumns,
    })?;
    Ok(Content::Text { options, survey })
}

fn parquet_columns(
    path: &std::path::Path,
    cancel: &CancellationToken,
) -> Result<Vec<ColumnSpec>, Problem> {
    use sqlly_lance::transfer::{ImportInspectionOptions, TransferFormat, inspect_import};
    let root = path.parent().ok_or(Problem::UnknownFormat)?;
    let options = ImportInspectionOptions {
        sample_rows: 1,
        max_file_bytes: MAX_BINARY_BYTES,
        ..ImportInspectionOptions::default()
    };
    let inspection = inspect_import(root, path, TransferFormat::Parquet, options, cancel, |_| {})
        .map_err(|error| Problem::Unreadable(error.to_string()))?;
    Ok(inspection
        .source_schema
        .fields()
        .iter()
        .map(|field| ColumnSpec {
            name: field.name().clone(),
            ty: parquet_type(&field.data_type().to_string()),
        })
        .collect())
}

/// The type that keeps a Parquet column's values, by the documented table of
/// conversions. <https://learn.microsoft.com/kusto/management/parquet-mapping>
fn parquet_type(arrow: &str) -> ScalarType {
    let name = arrow
        .split(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or_default();
    match name {
        "Boolean" => ScalarType::Bool,
        "Int8" | "Int16" | "Int32" | "UInt8" | "UInt16" => ScalarType::Int,
        "Int64" | "UInt32" => ScalarType::Long,
        "UInt64" => ScalarType::Decimal,
        "Float16" | "Float32" | "Float64" => ScalarType::Real,
        "Utf8" | "LargeUtf8" | "Utf8View" => ScalarType::String,
        "Timestamp" | "Date32" | "Date64" => ScalarType::DateTime,
        name if name.starts_with("Decimal") => ScalarType::Decimal,
        _ => ScalarType::Dynamic,
    }
}

/// What the check of every value found.
#[derive(Clone, Debug, Default)]
pub struct Checked {
    /// `None` for a file that is sent unread.
    pub records: Option<u64>,
    pub bytes: u64,
    pub largest_record: usize,
    pub findings: Vec<Finding>,
    pub notes: NoteCounts,
    /// The encoded data, when it is small enough for a command.
    pub inline: Option<String>,
}

/// Convert every value as it will be sent, and send nothing. Blocking.
pub fn check(
    inspected: &Inspected,
    targets: Vec<Target>,
    allow_rounding: bool,
    progress: &Progress,
    cancel: &CancellationToken,
) -> Result<Checked, Problem> {
    let Content::Text { options, survey } = &inspected.content else {
        return Ok(Checked {
            bytes: inspected.bytes,
            ..Checked::default()
        });
    };
    let mut encoder = Encoder::new(targets, allow_rounding, INLINE_BYTES as usize);
    let mut chunks = 0u64;
    let records = encode(
        inspected,
        *options,
        survey,
        &mut encoder,
        |_| {
            chunks += 1;
            !cancel.is_cancelled()
        },
        progress,
    )?;
    let last = encoder.finish();
    Ok(Checked {
        records: Some(records),
        bytes: encoder.total_bytes(),
        largest_record: encoder.largest_record(),
        findings: encoder.findings().to_vec(),
        notes: encoder.notes(),
        inline: last
            .filter(|_| chunks == 0)
            .and_then(|chunk| String::from_utf8(chunk.bytes).ok()),
    })
}

/// Run every record through `encoder`; `full` gets each finished chunk and
/// returns whether to go on. The number of records read.
fn encode(
    inspected: &Inspected,
    options: ReadOptions,
    survey: &Survey,
    encoder: &mut Encoder,
    mut full: impl FnMut(sqlly_kusto::ingest_plan::Chunk) -> bool,
    progress: &Progress,
) -> Result<u64, Problem> {
    if inspected.source.stamp()? != inspected.stamp {
        return Err(Problem::Changed);
    }
    let by_name: HashMap<String, usize> = survey
        .columns
        .iter()
        .enumerate()
        .map(|(at, column)| (column.name.clone(), at))
        .collect();
    let mut records = 0u64;
    for_each_record(inspected.source.open()?, options, |record| {
        if record.number == 0 {
            return Flow::Continue;
        }
        records += 1;
        if records.is_multiple_of(10_000) {
            let _ = progress.send(records);
        }
        let number = record.number;
        let row = arrange(record, &by_name, survey.columns.len());
        let rejected = encoder.push(number, &row).is_some_and(|chunk| !full(chunk));
        if rejected { Flow::Stop } else { Flow::Continue }
    })?;
    if records != survey.records {
        return Err(Problem::Changed);
    }
    Ok(records)
}

/// One confirmed load.
pub struct Plan {
    pub profile: ConnectionProfile,
    pub database: String,
    pub table: String,
    /// Tags queued data so that its rows can be counted.
    pub load_id: String,
    pub route: Route,
    pub inspected: Arc<Inspected>,
    pub targets: Vec<Target>,
    pub allow_rounding: bool,
    pub records: Option<u64>,
}

/// How a load ended.
pub struct Sent {
    pub report: LoadReport,
    /// What ended it on this side, before or between requests.
    pub trouble: Option<Trouble>,
}

pub enum Trouble {
    Source(Problem),
    /// The ingestion service lent no storage or no identity.
    NothingLent,
}

struct Piece {
    records: u64,
    raw_bytes: u64,
    body: Vec<u8>,
}

/// Send the data. Stops at the first piece that is not accepted: whatever
/// refused it would refuse the next, and the report says what was not sent.
pub async fn send(plan: Plan, progress: Progress, cancel: CancellationToken) -> Sent {
    let mut sent = Sent {
        report: LoadReport::new(plan.route, plan.records),
        trouble: None,
    };
    let plan = Arc::new(plan);
    let queue = match plan.route {
        Route::Queued => match Queue::open(&plan.profile).await {
            Ok(queue) => Some(queue),
            Err(Ok(error)) => {
                sent.report
                    .pieces
                    .push(refused(plan.records.unwrap_or(0), error));
                return sent;
            }
            Err(Err(())) => {
                sent.trouble = Some(Trouble::NothingLent);
                return sent;
            }
        },
        Route::Streaming | Route::Inline => None,
    };
    // One piece waits while one is sent, so memory holds two at most.
    let (pieces, mut arriving) = mpsc::channel::<Piece>(1);
    let producer = tokio::task::spawn_blocking({
        let plan = plan.clone();
        move || produce(&plan, &pieces)
    });
    let mut done = 0;
    let mut halted = false;
    while let Some(piece) = arriving.recv().await {
        if cancel.is_cancelled() {
            sent.report.stopped = true;
            halted = true;
            break;
        }
        let records = piece.records;
        let result = match &queue {
            Some(queue) => queue.send(&plan, piece, done, &cancel).await,
            None => stream_csv(&plan.profile, &plan.table, piece.body, &cancel)
                .await
                .map(|()| PieceResult::Landed { records }),
        };
        done += 1;
        match result {
            Ok(result) => sent.report.pieces.push(result),
            Err(SendError::Refused(reason)) => {
                sent.report
                    .pieces
                    .push(PieceResult::Refused { records, reason });
                halted = true;
            }
            Err(SendError::NoAnswer(reason)) => {
                sent.report
                    .pieces
                    .push(PieceResult::NoAnswer { records, reason });
                sent.report.stopped = cancel.is_cancelled();
                halted = true;
            }
        }
        let _ = progress.send(sent.report.tally().landed + sent.report.tally().queued);
        if halted {
            break;
        }
    }
    drop(arriving);
    let produced = producer.await;
    if !halted {
        sent.trouble = match produced {
            Ok(Ok(())) => None,
            Ok(Err(problem)) => Some(Trouble::Source(problem)),
            Err(error) => Some(Trouble::Source(Problem::Unreadable(error.to_string()))),
        };
    }
    sent
}

fn refused(records: u64, error: SendError) -> PieceResult {
    let (SendError::Refused(reason) | SendError::NoAnswer(reason)) = error;
    PieceResult::Refused { records, reason }
}

fn produce(plan: &Plan, pieces: &mpsc::Sender<Piece>) -> Result<(), Problem> {
    let inspected = &plan.inspected;
    let queued = plan.route == Route::Queued;
    let Content::Text { options, survey } = &inspected.content else {
        let Source::File(path) = &inspected.source else {
            return Err(Problem::UnknownFormat);
        };
        if inspected.source.stamp()? != inspected.stamp {
            return Err(Problem::Changed);
        }
        let body = std::fs::read(path)?;
        if body.len() as u64 != inspected.bytes {
            return Err(Problem::Changed);
        }
        let _ = pieces.blocking_send(Piece {
            records: 0,
            raw_bytes: inspected.bytes,
            body,
        });
        return Ok(());
    };
    let size = if queued {
        QUEUED_FILE_BYTES
    } else {
        STREAM_REQUEST_BYTES
    };
    let mut encoder = Encoder::new(plan.targets.clone(), plan.allow_rounding, size);
    let mut failed = None;
    let mut give = |chunk: sqlly_kusto::ingest_plan::Chunk| {
        let raw_bytes = chunk.bytes.len() as u64;
        let body = if queued {
            match gzip(&chunk.bytes) {
                Ok(body) => body,
                Err(error) => {
                    failed = Some(error);
                    return false;
                }
            }
        } else {
            chunk.bytes
        };
        pieces
            .blocking_send(Piece {
                records: chunk.records,
                raw_bytes,
                body,
            })
            .is_ok()
    };
    let (unread, _) = mpsc::unbounded_channel();
    let read = encode(
        inspected,
        *options,
        survey,
        &mut encoder,
        &mut give,
        &unread,
    );
    if read.is_ok()
        && let Some(last) = encoder.finish()
    {
        give(last);
    }
    match (failed, read) {
        (Some(error), _) => Err(error.into()),
        (None, read) => read.map(|_| ()),
    }
}

fn gzip(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(bytes)?;
    encoder.finish()
}

fn raw(answer: MaterializedResultSet) -> RawTable {
    RawTable {
        columns: answer.columns,
        rows: answer.rows,
        truncated: false,
    }
}

/// The ingestion service, with what it lent for this load.
struct Queue {
    service: IngestService,
    lent: Resources,
    identity: sqlly_kusto::ingest_plan::source::Secret,
}

impl Queue {
    /// `Err(Ok(_))` is the service's own refusal, `Err(Err(()))` an answer
    /// without the storage or identity a load needs.
    async fn open(profile: &ConnectionProfile) -> Result<Self, Result<SendError, ()>> {
        let service = IngestService::open(profile).map_err(Ok)?;
        let lent = service.resources().await.map_err(Ok)?;
        let identity = service.identity().await.map_err(Ok)?;
        Ok(Self {
            service,
            lent: Resources::read(&raw(lent)).ok_or(Err(()))?,
            identity: read_identity(&raw(identity)).ok_or(Err(()))?,
        })
    }

    async fn send(
        &self,
        plan: &Plan,
        piece: Piece,
        at: usize,
        cancel: &CancellationToken,
    ) -> Result<PieceResult, SendError> {
        let source_id = uuid::Uuid::new_v4().to_string();
        let (format, extension, mapping) = match &plan.inspected.content {
            Content::Text { .. } => ("csv", "csv.gz", None),
            Content::Binary { format, columns } => {
                let (name, extension, kind) = match format {
                    BinaryFormat::Parquet => ("parquet", "parquet", MappingKind::Parquet),
                    BinaryFormat::Avro => ("avro", "avro", MappingKind::Avro),
                };
                let label = match format {
                    BinaryFormat::Parquet => "Parquet",
                    BinaryFormat::Avro => "Avro",
                };
                let mapping = file_mapping(kind, columns, &plan.targets);
                (
                    name,
                    extension,
                    Some((label.to_string(), mapping.to_json().to_string())),
                )
            }
        };
        let container = &self.lent.containers[at % self.lent.containers.len()];
        let queue = &self.lent.queues[at % self.lent.queues.len()];
        let blob = container.signed(&format!("sqlly_{source_id}.{extension}"));
        let file = QueuedFile {
            source_id: source_id.clone(),
            database: plan.database.clone(),
            table: plan.table.clone(),
            raw_bytes: piece.raw_bytes,
            format: format.to_string(),
            tag: load_tag(&plan.load_id),
            mapping,
        };
        let message = file.message(&blob, &self.identity).ok_or_else(|| {
            SendError::Refused("the queue message is larger than 64 KB".to_string())
        })?;
        self.service.upload(&blob, piece.body, cancel).await?;
        self.service
            .enqueue(&queue.signed("messages"), message, cancel)
            .await?;
        Ok(PieceResult::Queued {
            records: plan.records.map(|_| piece.records),
            source_id,
        })
    }
}

/// Each target column from the file's field of the name it was matched to.
fn file_mapping(kind: MappingKind, columns: &[ColumnSpec], targets: &[Target]) -> Mapping {
    let mut mapping = Mapping {
        kind,
        entries: Vec::new(),
    };
    for target in targets {
        if let Some(column) = target.source.and_then(|at| columns.get(at)) {
            mapping.entries.push(sqlly_kusto::mapping::Entry {
                column: target.name.clone(),
                ty: Some(target.ty),
                from: path_to(&column.name),
                ..Default::default()
            });
        }
    }
    mapping
}

/// Failures the ingestion service has reported for `source_ids`. It looks at
/// the newest messages only and takes none away, so none found is not proof
/// that none exist.
pub async fn failures(
    profile: ConnectionProfile,
    source_ids: Vec<String>,
    cancel: CancellationToken,
) -> Result<Vec<QueueFailure>, SendError> {
    let service = IngestService::open(&profile)?;
    let lent = Resources::read(&raw(service.resources().await?)).unwrap_or_default();
    let mut found = Vec::new();
    for queue in &lent.failure_queues {
        let answer = service.peek(&queue.signed("messages"), &cancel).await?;
        found.extend(
            read_failures(&answer)
                .into_iter()
                .filter(|failure| source_ids.contains(&failure.source_id)),
        );
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet() -> (Progress, CancellationToken) {
        (mpsc::unbounded_channel().0, CancellationToken::new())
    }

    fn pasted(text: &str) -> Inspected {
        let (progress, cancel) = quiet();
        inspect(Source::Pasted(text.into()), true, &progress, &cancel).unwrap()
    }

    fn targets(inspected: &Inspected) -> Vec<Target> {
        inspected
            .columns()
            .into_iter()
            .enumerate()
            .map(|(at, column)| Target {
                name: column.name,
                ty: column.ty,
                source: Some(at),
            })
            .collect()
    }

    fn plan(inspected: Inspected, route: Route) -> Plan {
        Plan {
            profile: sqlly_engines::kusto::profile_for(
                "t",
                "https://help.kusto.windows.net",
                None,
                None,
            ),
            database: "db".into(),
            table: "T".into(),
            load_id: "1".into(),
            route,
            targets: targets(&inspected),
            allow_rounding: false,
            records: Some(1),
            inspected: Arc::new(inspected),
        }
    }

    fn pieces(plan: Plan) -> (Vec<Piece>, Result<(), Problem>) {
        let (sender, mut receiver) = mpsc::channel(1);
        let producer = std::thread::spawn(move || produce(&plan, &sender));
        let mut out = Vec::new();
        while let Some(piece) = receiver.blocking_recv() {
            out.push(piece);
        }
        (out, producer.join().unwrap())
    }

    #[test]
    fn what_is_checked_is_what_is_sent() {
        let text = "\u{feff}n,s\n9007199254740993,\"a\"\"b\n,c\"\n,\n";
        let (progress, cancel) = quiet();
        let inspected = pasted(text);
        let checked = check(&inspected, targets(&inspected), false, &progress, &cancel).unwrap();
        assert_eq!(checked.records, Some(2));
        assert!(checked.findings.is_empty());
        let (sent, result) = pieces(plan(inspected, Route::Streaming));
        assert!(result.is_ok());
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].records, 2);
        let body = String::from_utf8(sent[0].body.clone()).unwrap();
        assert_eq!(body, "9007199254740993,\"a\"\"b\n,c\"\n,\"\"\n");
        assert_eq!(checked.inline, Some(body));
    }

    #[test]
    fn a_queued_file_unpacks_to_the_same_bytes() {
        let (sent, _) = pieces(plan(pasted("a\n1\n2\n"), Route::Queued));
        let mut text = String::new();
        std::io::Read::read_to_string(
            &mut flate2::read::GzDecoder::new(&sent[0].body[..]),
            &mut text,
        )
        .unwrap();
        assert_eq!(text, "1\n2\n");
        assert_eq!(sent[0].raw_bytes, 4);
    }

    #[test]
    fn a_file_that_changes_is_not_loaded() {
        let dir = std::env::temp_dir().join(format!("sqlly-ingest-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.csv");
        std::fs::write(&path, "a\n1\n").unwrap();
        let (progress, cancel) = quiet();
        let inspected = inspect(Source::File(path.clone()), true, &progress, &cancel).unwrap();
        std::fs::write(&path, "a\n1\n2\n").unwrap();
        let (sent, result) = pieces(plan(inspected, Route::Streaming));
        assert!(sent.is_empty());
        assert!(matches!(result, Err(Problem::Changed)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parquet_types_follow_the_documented_conversions() {
        assert_eq!(parquet_type("UInt64"), ScalarType::Decimal);
        assert_eq!(parquet_type("Timestamp(µs, \"UTC\")"), ScalarType::DateTime);
        assert_eq!(parquet_type("Decimal128(38, 2)"), ScalarType::Decimal);
        assert_eq!(parquet_type("List(Int64)"), ScalarType::Dynamic);
    }
}
