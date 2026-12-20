//! Bounded, read-only Delta log replay for one table.
//!
//! Follows the Delta transaction protocol
//! (<https://github.com/delta-io/delta/blob/master/PROTOCOL.md>): the newest
//! readable checkpoint — classic single-file `n.checkpoint.parquet`,
//! multi-part `n.checkpoint.o.p.parquet`, or V2 UUID-named
//! `n.checkpoint.<uuid>.{json,parquet}` including `_sidecars/*.parquet` —
//! gives the live `add` files, `metaData` and `protocol`; the JSON commits
//! after it are replayed on top. When no checkpoint is usable, replay falls
//! back to the JSON commits if version 0 is still retained.
//!
//! Only `_delta_log` is ever read, never a data file. Every read is capped
//! ([`LogLimits`]); anything the caps cut short is reported in
//! [`TableLog::gaps`] instead of being guessed.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, TimeZone, Utc};

use crate::drift::{DeltaColumn, parse_delta_schema_string};
use crate::rest::ApiError;

/// One path from a directory listing, relative to the item root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub last_modified: Option<DateTime<Utc>>,
}

impl LogEntry {
    /// The last path segment.
    pub fn file_name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct LogListing {
    pub entries: Vec<LogEntry>,
    /// False when paging stopped at its budget.
    pub complete: bool,
}

/// Where Delta logs are read from: OneLake in the app, memory in tests and
/// the sample tenant.
#[async_trait::async_trait(?Send)]
pub trait LogStore {
    /// Direct children of `dir`.
    async fn list(&self, dir: &str) -> Result<LogListing, ApiError>;
    /// The file's bytes, or only its first `prefix` bytes.
    async fn read(&self, path: &str, prefix: Option<u64>) -> Result<Vec<u8>, ApiError>;
}

/// In-memory files for tests and the sample tenant. Directories are implied
/// by file paths; paths under a denied prefix answer 403.
#[derive(Clone, Debug, Default)]
pub struct MemoryLogStore {
    files: BTreeMap<String, (Vec<u8>, Option<DateTime<Utc>>)>,
    denied: Vec<String>,
}

impl MemoryLogStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put(&mut self, path: &str, bytes: Vec<u8>, modified: Option<DateTime<Utc>>) {
        self.files
            .insert(path.trim_matches('/').to_string(), (bytes, modified));
    }

    pub fn remove(&mut self, path: &str) {
        self.files.remove(path.trim_matches('/'));
    }

    /// Adds every file of `other`.
    pub fn extend(&mut self, other: &MemoryLogStore) {
        self.files
            .extend(other.files.iter().map(|(k, v)| (k.clone(), v.clone())));
        self.denied.extend(other.denied.iter().cloned());
    }

    /// Reads and listings under `prefix` answer 403.
    pub fn deny(&mut self, prefix: &str) {
        self.denied.push(prefix.trim_matches('/').to_string());
    }

    fn check(&self, path: &str) -> Result<(), ApiError> {
        if self
            .denied
            .iter()
            .any(|d| path == d || path.starts_with(&format!("{d}/")))
        {
            return Err(ApiError::Forbidden {
                message: "This identity does not have permission to read this path in OneLake."
                    .into(),
                request_id: Some("sample-onelake-0403".into()),
            });
        }
        Ok(())
    }

    fn not_found(path: &str) -> ApiError {
        ApiError::NotFound {
            message: format!("The specified path does not exist: {path}"),
            request_id: None,
        }
    }
}

#[async_trait::async_trait(?Send)]
impl LogStore for MemoryLogStore {
    async fn list(&self, dir: &str) -> Result<LogListing, ApiError> {
        let dir = dir.trim_matches('/');
        self.check(dir)?;
        let prefix = format!("{dir}/");
        let mut dirs = BTreeSet::new();
        let mut entries = Vec::new();
        for (path, (bytes, modified)) in &self.files {
            let Some(rest) = path.strip_prefix(&prefix) else {
                continue;
            };
            match rest.split_once('/') {
                Some((child, _)) => {
                    dirs.insert(child.to_string());
                }
                None => entries.push(LogEntry {
                    path: path.clone(),
                    is_dir: false,
                    size: bytes.len() as u64,
                    last_modified: *modified,
                }),
            }
        }
        if dirs.is_empty() && entries.is_empty() {
            return Err(Self::not_found(dir));
        }
        entries.extend(dirs.into_iter().map(|d| LogEntry {
            path: format!("{prefix}{d}"),
            is_dir: true,
            size: 0,
            last_modified: None,
        }));
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(LogListing {
            entries,
            complete: true,
        })
    }

    async fn read(&self, path: &str, prefix: Option<u64>) -> Result<Vec<u8>, ApiError> {
        let path = path.trim_matches('/');
        self.check(path)?;
        let (bytes, _) = self.files.get(path).ok_or_else(|| Self::not_found(path))?;
        let n = prefix.map_or(bytes.len(), |p| {
            bytes.len().min(usize::try_from(p).unwrap_or(usize::MAX))
        });
        Ok(bytes[..n].to_vec())
    }
}

/// Caps on one table's log read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogLimits {
    /// Largest checkpoint (all parts together) read.
    pub max_checkpoint_bytes: u64,
    /// Largest single JSON commit read in full.
    pub max_commit_bytes: u64,
    /// Commits after the checkpoint replayed for the live state.
    pub max_state_commits: usize,
    /// Older commits whose `commitInfo` is read for history.
    pub max_history_commits: usize,
    /// Bytes read from the start of a commit kept only for its history:
    /// writers put `commitInfo` first.
    pub history_prefix_bytes: u64,
    /// All bytes read for one table.
    pub max_total_bytes: u64,
}

impl Default for LogLimits {
    fn default() -> Self {
        Self {
            max_checkpoint_bytes: 64 * 1024 * 1024,
            max_commit_bytes: 8 * 1024 * 1024,
            max_state_commits: 500,
            max_history_commits: 200,
            history_prefix_bytes: 64 * 1024,
            max_total_bytes: 128 * 1024 * 1024,
        }
    }
}

/// A table's place under the lakehouse's `Tables` folder.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TablePath {
    /// Schema in a schema-enabled lakehouse (`Tables/{schema}/{table}`).
    pub schema: Option<String>,
    pub name: String,
}

impl TablePath {
    pub fn new(schema: Option<&str>, name: &str) -> Self {
        Self {
            schema: schema.map(str::to_string),
            name: name.to_string(),
        }
    }

    /// `Tables/{name}` or `Tables/{schema}/{name}`.
    pub fn dir(&self) -> String {
        match &self.schema {
            Some(s) => format!("Tables/{s}/{}", self.name),
            None => format!("Tables/{}", self.name),
        }
    }

    pub fn log_dir(&self) -> String {
        format!("{}/_delta_log", self.dir())
    }

    /// `schema.table`, or the bare name.
    pub fn display(&self) -> String {
        match &self.schema {
            Some(s) => format!("{s}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Protocol {
    pub min_reader_version: Option<i64>,
    pub min_writer_version: Option<i64>,
    pub reader_features: Vec<String>,
    pub writer_features: Vec<String>,
}

impl Protocol {
    pub fn has_feature(&self, name: &str) -> bool {
        self.reader_features
            .iter()
            .chain(&self.writer_features)
            .any(|f| f == name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Metadata {
    pub schema_string: String,
    /// Logical column names: in column-mapping mode `name` and `id` the
    /// schema's `name` is the logical name and the physical one lives in
    /// field metadata, which is never shown.
    pub columns: Result<Vec<DeltaColumn>, String>,
    pub partition_columns: Vec<String>,
    pub configuration: BTreeMap<String, String>,
}

impl Metadata {
    pub fn from_parts(
        schema_string: String,
        partition_columns: Vec<String>,
        configuration: BTreeMap<String, String>,
    ) -> Self {
        Self {
            columns: parse_delta_schema_string(&schema_string),
            schema_string,
            partition_columns,
            configuration,
        }
    }

    pub fn property(&self, key: &str) -> Option<&str> {
        self.configuration.get(key).map(String::as_str)
    }

    /// `none`, `name` or `id`; absent means `none`.
    pub fn column_mapping_mode(&self) -> &str {
        self.property("delta.columnMapping.mode").unwrap_or("none")
    }
}

/// Where a commit's time came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeSource {
    /// `commitInfo.inCommitTimestamp` (in-commit timestamps feature).
    InCommit,
    /// `commitInfo.timestamp`.
    CommitInfo,
    /// The commit file's last-modified time from the listing.
    FileTime,
}

/// One commit as its `commitInfo` records it. `operation` is `None` when
/// the commit had no `commitInfo` in the bytes read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitSummary {
    pub version: u64,
    pub timestamp: Option<DateTime<Utc>>,
    pub time_source: Option<TimeSource>,
    pub operation: Option<String>,
    /// `operationParameters`, values rendered as strings.
    pub parameters: BTreeMap<String, String>,
}

/// Live data files at the replayed version.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct FileStats {
    pub count: u64,
    pub total_bytes: u64,
    /// Files under [`crate::table_health::SMALL_FILE_BYTES`].
    pub small_files: u64,
    pub with_deletion_vectors: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckpointRefusal {
    /// `n.checkpoint.{uuid}.json|parquet`: a V2 checkpoint.
    UuidNamed,
    /// The checkpoint keeps its files in `_sidecars`.
    Sidecars,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointUsed {
    pub version: u64,
    pub parts: u32,
    pub bytes: u64,
}

/// Why part of a table's log was not read. Each is shown as written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogGap {
    /// The `_delta_log` listing stopped at its page budget.
    ListingIncomplete {
        entries: usize,
    },
    /// The folder has no commits or checkpoints.
    NoLog,
    CheckpointRefused {
        version: u64,
        reason: CheckpointRefusal,
    },
    CheckpointTooLarge {
        version: u64,
        bytes: u64,
        budget: u64,
    },
    CheckpointUnreadable {
        version: u64,
        message: String,
    },
    /// No usable checkpoint and version 0 is no longer retained, so the
    /// live files cannot be rebuilt from the JSON commits.
    NoReplayBase {
        oldest_retained: u64,
    },
    /// Replay stopped at the commit cap.
    StateCommitsCapped {
        replayed_to: u64,
        latest: u64,
    },
    CommitTooLarge {
        version: u64,
        bytes: u64,
        budget: u64,
    },
    CommitUnreadable {
        version: u64,
        message: String,
    },
    /// A version between the checkpoint and the newest commit is missing.
    MissingCommit {
        version: u64,
    },
    /// The per-table byte budget ran out.
    ByteBudget {
        budget: u64,
    },
    /// Older retained commits whose history was not read.
    HistoryCapped {
        unread: usize,
    },
}

/// Everything read from one table's log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableLog {
    pub table: TablePath,
    /// Newest commit version found.
    pub latest_version: Option<u64>,
    /// The version the live state was replayed to.
    pub state_version: Option<u64>,
    pub state_committed_at: Option<DateTime<Utc>>,
    pub metadata: Option<Metadata>,
    pub protocol: Option<Protocol>,
    /// `None` when the live files could not be rebuilt.
    pub files: Option<FileStats>,
    /// Newest first.
    pub history: Vec<CommitSummary>,
    pub oldest_retained_version: Option<u64>,
    /// Every retained commit's history was read.
    pub history_complete: bool,
    pub checkpoint: Option<CheckpointUsed>,
    pub bytes_read: u64,
    pub gaps: Vec<LogGap>,
}

impl TableLog {
    fn empty(table: TablePath) -> Self {
        Self {
            table,
            latest_version: None,
            state_version: None,
            state_committed_at: None,
            metadata: None,
            protocol: None,
            files: None,
            history: Vec::new(),
            oldest_retained_version: None,
            history_complete: false,
            checkpoint: None,
            bytes_read: 0,
            gaps: Vec::new(),
        }
    }

    /// True when anything was cut short.
    pub fn is_partial(&self) -> bool {
        !self.gaps.is_empty()
    }

    /// The Delta schema at the replayed version, for schema drift.
    pub fn delta_schema(&self) -> Option<crate::drift::DeltaSchema> {
        let meta = self.metadata.as_ref()?;
        let columns = meta.columns.as_ref().ok()?.clone();
        Some(crate::drift::DeltaSchema {
            table: self.table.display(),
            version: self.state_version?,
            committed_at: self.state_committed_at?,
            columns,
        })
    }
}

// ---- log file names ---------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum LogFile {
    Commit(u64),
    Checkpoint(u64),
    CheckpointPart { version: u64, part: u32, parts: u32 },
    UuidCheckpoint { version: u64, is_json: bool },
    LastCheckpoint,
    Other,
}

fn digits(s: &str, len: usize) -> Option<u64> {
    (s.len() == len && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

fn classify_name(name: &str) -> LogFile {
    if name == "_last_checkpoint" {
        return LogFile::LastCheckpoint;
    }
    let Some((head, rest)) = name.split_once('.') else {
        return LogFile::Other;
    };
    let Some(version) = digits(head, 20) else {
        return LogFile::Other;
    };
    if rest == "json" {
        return LogFile::Commit(version);
    }
    let Some(cp) = rest.strip_prefix("checkpoint.") else {
        return LogFile::Other;
    };
    if cp == "parquet" {
        return LogFile::Checkpoint(version);
    }
    let segs: Vec<&str> = cp.split('.').collect();
    match segs.as_slice() {
        [o, p, "parquet"] => match (digits(o, 10), digits(p, 10)) {
            (Some(part), Some(parts)) if part >= 1 && part <= parts => {
                // Ten digits can exceed `u32`; such a name is not a part.
                match (u32::try_from(part), u32::try_from(parts)) {
                    (Ok(part), Ok(parts)) => LogFile::CheckpointPart {
                        version,
                        part,
                        parts,
                    },
                    _ => LogFile::Other,
                }
            }
            _ => LogFile::Other,
        },
        [_uuid, "json"] => LogFile::UuidCheckpoint {
            version,
            is_json: true,
        },
        [_uuid, "parquet"] => LogFile::UuidCheckpoint {
            version,
            is_json: false,
        },
        _ => LogFile::Other,
    }
}

/// `n` zero-padded to 20 digits.
pub fn version_name(version: u64) -> String {
    format!("{version:020}")
}

// ---- actions ----------------------------------------------------------------

/// An `add` or `remove` file key: path plus deletion vector identity, as
/// the protocol reconciles them.
type FileKey = (String, String);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LiveFile {
    size: u64,
    has_dv: bool,
}

#[derive(Default)]
struct State {
    files: HashMap<FileKey, LiveFile>,
    metadata: Option<Metadata>,
    protocol: Option<Protocol>,
}

impl State {
    fn stats(&self) -> FileStats {
        let mut s = FileStats::default();
        for f in self.files.values() {
            s.count += 1;
            // Sizes come straight from the log: a corrupt one must not
            // overflow the total.
            s.total_bytes = s.total_bytes.saturating_add(f.size);
            if f.size < crate::table_health::SMALL_FILE_BYTES {
                s.small_files += 1;
            }
            if f.has_dv {
                s.with_deletion_vectors += 1;
            }
        }
        s
    }

    /// Applies one whole commit's actions, in the order written.
    fn apply(&mut self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::Add(key, file) => {
                    self.files.insert(key, file);
                }
                Action::Remove(key) => {
                    self.files.remove(&key);
                }
                Action::Metadata(meta) => self.metadata = Some(meta),
                Action::Protocol(protocol) => self.protocol = Some(protocol),
            }
        }
    }
}

/// One state-changing action of a JSON commit.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    Add(FileKey, LiveFile),
    Remove(FileKey),
    Metadata(Metadata),
    Protocol(Protocol),
}

/// A JSON commit parsed whole: its `commitInfo` and its actions, not yet
/// applied. Parsing is pure and the result is `Send`, so it can run off the
/// thread that does the reads.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedCommit {
    summary: CommitSummary,
    actions: Vec<Action>,
}

/// Where the CPU-bound steps of a log read run: decoding a Parquet
/// checkpoint and parsing a large JSON commit. [`Inline`] runs them where
/// the read is awaited; an app passes its own to move them to a worker
/// thread and keep its UI thread free.
pub trait Offload {
    fn run<R: Send + 'static>(
        &self,
        work: impl FnOnce() -> R + Send + 'static,
    ) -> impl Future<Output = R>;
}

/// Runs the work on the calling thread.
#[derive(Clone, Copy, Debug, Default)]
pub struct Inline;

impl Offload for Inline {
    fn run<R: Send + 'static>(
        &self,
        work: impl FnOnce() -> R + Send + 'static,
    ) -> impl Future<Output = R> {
        std::future::ready(work())
    }
}

/// Commits smaller than this are parsed where the read is awaited: handing
/// them to another thread costs more than parsing them.
const OFFLOAD_MIN_COMMIT_BYTES: usize = 256 * 1024;

/// Most parts a checkpoint named by `_last_checkpoint` may have. Writers
/// split checkpoints into a handful of parts; the hint is not trusted to
/// name more files than this.
pub const MAX_HINTED_CHECKPOINT_PARTS: u32 = 256;

fn json_string_map(v: Option<&serde_json::Value>) -> BTreeMap<String, String> {
    v.and_then(|m| m.as_object())
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    let text = match v {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    (k.clone(), text)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn json_strings(v: Option<&serde_json::Value>) -> Vec<String> {
    v.and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn dv_key(dv: Option<&serde_json::Value>) -> String {
    match dv.filter(|d| d.is_object()) {
        Some(d) => {
            let part = |k: &str| match d.get(k) {
                None | Some(serde_json::Value::Null) => String::new(),
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
            };
            format!(
                "{}|{}|{}",
                part("storageType"),
                part("pathOrInlineDv"),
                part("offset")
            )
        }
        None => String::new(),
    }
}

fn millis(ms: i64) -> Option<DateTime<Utc>> {
    Utc.timestamp_millis_opt(ms).single()
}

/// Parses one JSON commit read in full. Nothing is applied here: a commit
/// with a bad line is an `Err` and changes no state.
fn parse_commit(
    bytes: &[u8],
    version: u64,
    file_time: Option<DateTime<Utc>>,
) -> Result<ParsedCommit, String> {
    parse_commit_text(&String::from_utf8_lossy(bytes), version, file_time, true)
}

/// One JSON commit's `commitInfo` and, with `with_actions`, its actions.
fn parse_commit_text(
    text: &str,
    version: u64,
    file_time: Option<DateTime<Utc>>,
    with_actions: bool,
) -> Result<ParsedCommit, String> {
    let mut summary = CommitSummary {
        version,
        timestamp: file_time,
        time_source: file_time.map(|_| TimeSource::FileTime),
        operation: None,
        parameters: BTreeMap::new(),
    };
    let mut actions = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let action: serde_json::Value =
            serde_json::from_str(line).map_err(|e| format!("line {} is not JSON: {e}", n + 1))?;
        if let Some(info) = action.get("commitInfo") {
            summary.operation = info
                .get("operation")
                .and_then(|o| o.as_str())
                .map(str::to_string);
            summary.parameters = json_string_map(info.get("operationParameters"));
            if let Some(t) = info
                .get("inCommitTimestamp")
                .and_then(|t| t.as_i64())
                .and_then(millis)
            {
                summary.timestamp = Some(t);
                summary.time_source = Some(TimeSource::InCommit);
            } else if let Some(t) = info
                .get("timestamp")
                .and_then(|t| t.as_i64())
                .and_then(millis)
            {
                summary.timestamp = Some(t);
                summary.time_source = Some(TimeSource::CommitInfo);
            }
        }
        if !with_actions {
            continue;
        }
        if let Some(add) = action.get("add") {
            let path = add
                .get("path")
                .and_then(|p| p.as_str())
                .ok_or_else(|| format!("line {}: add without a path", n + 1))?;
            let dv = add.get("deletionVector").filter(|d| d.is_object());
            actions.push(Action::Add(
                (path.to_string(), dv_key(dv)),
                LiveFile {
                    size: add.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
                    has_dv: dv.is_some(),
                },
            ));
        } else if let Some(remove) = action.get("remove") {
            if let Some(path) = remove.get("path").and_then(|p| p.as_str()) {
                actions.push(Action::Remove((
                    path.to_string(),
                    dv_key(remove.get("deletionVector")),
                )));
            }
        } else if let Some(meta) = action.get("metaData") {
            actions.push(Action::Metadata(Metadata::from_parts(
                meta.get("schemaString")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string(),
                json_strings(meta.get("partitionColumns")),
                json_string_map(meta.get("configuration")),
            )));
        } else if let Some(p) = action.get("protocol") {
            actions.push(Action::Protocol(Protocol {
                min_reader_version: p.get("minReaderVersion").and_then(|v| v.as_i64()),
                min_writer_version: p.get("minWriterVersion").and_then(|v| v.as_i64()),
                reader_features: json_strings(p.get("readerFeatures")),
                writer_features: json_strings(p.get("writerFeatures")),
            }));
        }
    }
    Ok(ParsedCommit { summary, actions })
}

/// `commitInfo` from the start of a commit. A cut-off last line is
/// dropped; a commit with no `commitInfo` in the prefix reports none.
fn history_from_prefix(
    bytes: &[u8],
    version: u64,
    truncated: bool,
    file_time: Option<DateTime<Utc>>,
) -> CommitSummary {
    let text = String::from_utf8_lossy(bytes);
    let complete = if truncated {
        text.rfind('\n').map_or("", |i| &text[..i])
    } else {
        &text
    };
    let first_info = complete
        .lines()
        .find(|l| l.contains("\"commitInfo\""))
        .unwrap_or("");
    match parse_commit_text(first_info, version, file_time, false) {
        Ok(commit) => commit.summary,
        Err(_) => CommitSummary {
            version,
            timestamp: file_time,
            time_source: file_time.map(|_| TimeSource::FileTime),
            operation: None,
            parameters: BTreeMap::new(),
        },
    }
}

// ---- checkpoints ------------------------------------------------------------

/// What a checkpoint holds that matters here.
#[derive(Default)]
struct CheckpointActions {
    files: HashMap<FileKey, LiveFile>,
    metadata: Option<Metadata>,
    protocol: Option<Protocol>,
    sidecar_paths: Vec<String>,
}

mod checkpoint {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use parquet::file::reader::{FileReader, SerializedFileReader};
    use parquet::record::{Field, Row};
    use parquet::schema::types::{Type, TypePtr};

    use super::{CheckpointActions, LiveFile, Metadata, Protocol};

    /// Keeps only the columns replay needs; `add.stats` and the partition
    /// values are the bulk of a checkpoint and are never decoded.
    fn projection(root: &Type) -> Option<Type> {
        let mut keep: Vec<TypePtr> = Vec::new();
        for field in root.get_fields() {
            match field.name() {
                "metaData" | "protocol" => keep.push(field.clone()),
                "sidecar" => keep.push(field.clone()),
                "add" if field.is_group() => {
                    let wanted: Vec<TypePtr> = field
                        .get_fields()
                        .iter()
                        .filter(|f| matches!(f.name(), "path" | "size" | "deletionVector"))
                        .cloned()
                        .collect();
                    let info = field.get_basic_info();
                    let mut b = Type::group_type_builder(field.name())
                        .with_fields(wanted)
                        .with_converted_type(info.converted_type())
                        .with_logical_type(info.logical_type_ref().cloned());
                    if info.has_repetition() {
                        b = b.with_repetition(info.repetition());
                    }
                    keep.push(Arc::new(b.build().ok()?));
                }
                _ => {}
            }
        }
        Type::group_type_builder(root.name())
            .with_fields(keep)
            .build()
            .ok()
    }

    fn get<'a>(row: &'a Row, name: &str) -> Option<&'a Field> {
        row.get_column_iter()
            .find(|(n, _)| n.as_str() == name)
            .map(|(_, f)| f)
            .filter(|f| !matches!(f, Field::Null))
    }

    fn text(f: Option<&Field>) -> Option<String> {
        match f? {
            Field::Str(s) => Some(s.clone()),
            Field::Bytes(b) => std::str::from_utf8(b.data()).ok().map(str::to_string),
            other => Some(other.to_string()),
        }
    }

    fn int(f: Option<&Field>) -> Option<i64> {
        match f? {
            Field::Byte(v) => Some(i64::from(*v)),
            Field::Short(v) => Some(i64::from(*v)),
            Field::Int(v) => Some(i64::from(*v)),
            Field::Long(v) => Some(*v),
            Field::UInt(v) => Some(i64::from(*v)),
            Field::ULong(v) => i64::try_from(*v).ok(),
            _ => None,
        }
    }

    fn strings(f: Option<&Field>) -> Vec<String> {
        match f {
            Some(Field::ListInternal(list)) => list
                .elements()
                .iter()
                .filter_map(|e| text(Some(e)))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn string_map(f: Option<&Field>) -> BTreeMap<String, String> {
        match f {
            Some(Field::MapInternal(map)) => map
                .entries()
                .iter()
                .filter_map(|(k, v)| Some((text(Some(k))?, text(Some(v)).unwrap_or_default())))
                .collect(),
            _ => BTreeMap::new(),
        }
    }

    fn dv_key(dv: Option<&Field>) -> String {
        match dv {
            Some(Field::Group(g)) => {
                let part = |k: &str| match get(g, k) {
                    Some(Field::Str(s)) => s.clone(),
                    Some(Field::Null) | None => String::new(),
                    Some(other) => other.to_string(),
                };
                format!(
                    "{}|{}|{}",
                    part("storageType"),
                    part("pathOrInlineDv"),
                    part("offset")
                )
            }
            _ => String::new(),
        }
    }

    pub(super) fn read(bytes: Vec<u8>, out: &mut CheckpointActions) -> Result<(), String> {
        let reader =
            SerializedFileReader::new(bytes::Bytes::from(bytes)).map_err(|e| e.to_string())?;
        let root = reader.metadata().file_metadata().schema().clone();
        let rows = reader
            .get_row_iter(projection(&root))
            .map_err(|e| e.to_string())?;
        for row in rows {
            let row = row.map_err(|e| e.to_string())?;
            if let Some(Field::Group(add)) = get(&row, "add") {
                let Some(path) = text(get(add, "path")) else {
                    continue;
                };
                let dv = get(add, "deletionVector");
                out.files.insert(
                    (path, dv_key(dv)),
                    LiveFile {
                        size: int(get(add, "size"))
                            .and_then(|s| u64::try_from(s).ok())
                            .unwrap_or(0),
                        has_dv: matches!(dv, Some(Field::Group(_))),
                    },
                );
            } else if let Some(Field::Group(meta)) = get(&row, "metaData") {
                out.metadata = Some(Metadata::from_parts(
                    text(get(meta, "schemaString")).unwrap_or_default(),
                    strings(get(meta, "partitionColumns")),
                    string_map(get(meta, "configuration")),
                ));
            } else if let Some(Field::Group(p)) = get(&row, "protocol") {
                out.protocol = Some(Protocol {
                    min_reader_version: int(get(p, "minReaderVersion")),
                    min_writer_version: int(get(p, "minWriterVersion")),
                    reader_features: strings(get(p, "readerFeatures")),
                    writer_features: strings(get(p, "writerFeatures")),
                });
            } else if let Some(Field::Group(sc)) = get(&row, "sidecar") {
                if let Some(path) = text(get(sc, "path")) {
                    out.sidecar_paths.push(path);
                }
            } else if get(&row, "sidecar").is_some() {
                out.sidecar_paths.push(String::new());
            }
        }
        Ok(())
    }
}

/// Reads a checkpoint's Parquet parts. Pure, and its input and result are
/// `Send`: this is the step worth moving off a UI thread.
fn read_checkpoint_parts(parts: Vec<Vec<u8>>) -> Result<CheckpointActions, String> {
    let mut out = CheckpointActions::default();
    for bytes in parts {
        checkpoint::read(bytes, &mut out)?;
    }
    Ok(out)
}

/// Reads a V2 JSON checkpoint (line-delimited JSON with `add`, `metaData`,
/// `protocol`, and `sidecar` actions).
fn read_checkpoint_json(parts: Vec<Vec<u8>>) -> Result<CheckpointActions, String> {
    let mut out = CheckpointActions::default();
    for bytes in parts {
        let text =
            std::str::from_utf8(&bytes).map_err(|e| format!("checkpoint is not UTF-8: {e}"))?;
        for (i, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let action: serde_json::Value = serde_json::from_str(trimmed)
                .map_err(|e| format!("checkpoint line {}: {e}", i + 1))?;
            if let Some(add) = action.get("add") {
                if let Some(path) = add.get("path").and_then(|s| s.as_str()) {
                    let dv = add.get("deletionVector").filter(|d| !d.is_null());
                    let size = add.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
                    out.files.insert(
                        (path.to_string(), dv_key(dv)),
                        LiveFile {
                            size,
                            has_dv: dv.is_some(),
                        },
                    );
                }
            } else if let Some(meta) = action.get("metaData") {
                out.metadata = Some(Metadata::from_parts(
                    meta.get("schemaString")
                        .and_then(|s| s.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    json_strings(meta.get("partitionColumns")),
                    json_string_map(meta.get("configuration")),
                ));
            } else if let Some(p) = action.get("protocol") {
                out.protocol = Some(Protocol {
                    min_reader_version: p.get("minReaderVersion").and_then(|v| v.as_i64()),
                    min_writer_version: p.get("minWriterVersion").and_then(|v| v.as_i64()),
                    reader_features: json_strings(p.get("readerFeatures")),
                    writer_features: json_strings(p.get("writerFeatures")),
                });
            } else if let Some(sc) = action.get("sidecar")
                && let Some(path) = sc.get("path").and_then(|s| s.as_str())
            {
                out.sidecar_paths.push(path.to_string());
            }
        }
    }
    Ok(out)
}

/// Validates a file name from `_last_checkpoint` or a `sidecar` action so a
/// untrusted log entry cannot traverse outside `_delta_log` / `_sidecars`.
fn safe_log_filename(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.starts_with('.')
}

// ---- replay -----------------------------------------------------------------

struct Budget {
    used: u64,
    limit: u64,
}

impl Budget {
    fn allows(&self, more: u64) -> bool {
        self.used.saturating_add(more) <= self.limit
    }
}

#[derive(Clone, Debug)]
struct CheckpointCandidate {
    version: u64,
    paths: Vec<String>,
    bytes: Option<u64>,
    is_json: bool,
}

/// Reads one table's Delta log within `limits`. A missing log folder or a
/// denied listing is an `Err`; everything after that degrades into
/// [`TableLog::gaps`].
pub async fn read_table_log<S: LogStore + ?Sized>(
    store: &S,
    table: &TablePath,
    limits: &LogLimits,
) -> Result<TableLog, ApiError> {
    read_table_log_with(store, table, limits, &Inline).await
}

/// [`read_table_log`] with the checkpoint decode and large commit parses
/// run through `offload`.
pub async fn read_table_log_with<S: LogStore + ?Sized, O: Offload + ?Sized>(
    store: &S,
    table: &TablePath,
    limits: &LogLimits,
    offload: &O,
) -> Result<TableLog, ApiError> {
    let log_dir = table.log_dir();
    let listing = store.list(&log_dir).await?;
    let mut out = TableLog::empty(table.clone());
    let mut budget = Budget {
        used: 0,
        limit: limits.max_total_bytes,
    };
    if !listing.complete {
        out.gaps.push(LogGap::ListingIncomplete {
            entries: listing.entries.len(),
        });
    }

    let mut commits: BTreeMap<u64, &LogEntry> = BTreeMap::new();
    let mut single: BTreeMap<u64, &LogEntry> = BTreeMap::new();
    let mut multi: BTreeMap<u64, BTreeMap<u32, (&LogEntry, u32)>> = BTreeMap::new();
    let mut uuid: Vec<(u64, &LogEntry, bool)> = Vec::new();
    for e in listing.entries.iter().filter(|e| !e.is_dir) {
        match classify_name(e.file_name()) {
            LogFile::Commit(v) => {
                commits.insert(v, e);
            }
            LogFile::Checkpoint(v) => {
                single.insert(v, e);
            }
            LogFile::CheckpointPart {
                version,
                part,
                parts,
            } => {
                multi.entry(version).or_default().insert(part, (e, parts));
            }
            LogFile::UuidCheckpoint { version, is_json } => {
                uuid.push((version, e, is_json));
            }
            LogFile::LastCheckpoint | LogFile::Other => {}
        }
    }

    let mut candidates: Vec<CheckpointCandidate> = Vec::new();
    for (v, e) in &single {
        candidates.push(CheckpointCandidate {
            version: *v,
            paths: vec![e.path.clone()],
            bytes: Some(e.size),
            is_json: false,
        });
    }
    for (v, parts) in &multi {
        let expected = parts.values().next().map_or(0, |(_, p)| *p);
        let complete = expected as usize == parts.len()
            && parts.values().all(|(_, p)| *p == expected)
            && (1..=expected).all(|i| parts.contains_key(&i));
        if complete {
            candidates.push(CheckpointCandidate {
                version: *v,
                paths: parts.values().map(|(e, _)| e.path.clone()).collect(),
                bytes: Some(parts.values().map(|(e, _)| e.size).sum()),
                is_json: false,
            });
        }
    }
    for (v, e, is_json) in &uuid {
        candidates.push(CheckpointCandidate {
            version: *v,
            paths: vec![e.path.clone()],
            bytes: Some(e.size),
            is_json: *is_json,
        });
    }
    // A listing cut short misses the newest files: ask _last_checkpoint.
    if !listing.complete
        && let Some(hint) = read_last_checkpoint(store, &log_dir, &mut budget).await
    {
        match hint {
            LastCheckpoint::V2 {
                version,
                path,
                bytes,
            } => {
                if let Some(name) = path
                    && safe_log_filename(&name)
                    && !candidates.iter().any(|c| c.version == version)
                {
                    let is_json = name.ends_with(".json");
                    candidates.push(CheckpointCandidate {
                        version,
                        paths: vec![format!("{log_dir}/{name}")],
                        bytes,
                        is_json,
                    });
                }
            }
            LastCheckpoint::Classic {
                version,
                parts,
                bytes,
            } => {
                let paths = match parts {
                    // The hint is a file anyone with write access can
                    // edit: it never decides how many paths are built.
                    Some(p) if p > MAX_HINTED_CHECKPOINT_PARTS => None,
                    Some(p) if p > 1 => Some(
                        (1..=p)
                            .map(|i| {
                                format!(
                                    "{log_dir}/{}.checkpoint.{i:010}.{p:010}.parquet",
                                    version_name(version)
                                )
                            })
                            .collect(),
                    ),
                    _ => Some(vec![format!(
                        "{log_dir}/{}.checkpoint.parquet",
                        version_name(version)
                    )]),
                };
                match paths {
                    None => out.gaps.push(LogGap::CheckpointUnreadable {
                        version,
                        message: format!(
                            "_last_checkpoint names {} parts; at most {MAX_HINTED_CHECKPOINT_PARTS} are read",
                            parts.unwrap_or(0)
                        ),
                    }),
                    Some(paths) => {
                        if !candidates.iter().any(|c| c.version == version) {
                            candidates.push(CheckpointCandidate {
                                version,
                                paths,
                                bytes,
                                is_json: false,
                            });
                        }
                    }
                }
            }
        }
    }
    candidates.sort_by_key(|c| std::cmp::Reverse(c.version));

    let newest_listed = commits.keys().next_back().copied();
    let newest_checkpoint = candidates.first().map(|c| c.version);
    if newest_listed.is_none() && newest_checkpoint.is_none() {
        out.gaps.push(LogGap::NoLog);
        return Ok(out);
    }
    out.oldest_retained_version = commits.keys().next().copied();

    let mut state = State::default();
    let mut base: Option<u64> = None; // version the state is valid at
    for cand in &candidates {
        let total = cand.bytes.unwrap_or(0);
        if total > limits.max_checkpoint_bytes || !budget.allows(total) {
            out.gaps.push(LogGap::CheckpointTooLarge {
                version: cand.version,
                bytes: total,
                budget: limits.max_checkpoint_bytes.min(budget.limit),
            });
            continue;
        }
        // What this checkpoint may still take: its own cap and what is left
        // of the table's budget. The listed sizes are checked above, but a
        // checkpoint named by `_last_checkpoint` has none, so the running
        // total is checked after every part and reading stops at the first
        // byte over.
        let allowed = limits
            .max_checkpoint_bytes
            .min(budget.limit.saturating_sub(budget.used));
        let mut parts = Vec::new();
        let mut failed = None;
        let mut read_bytes = 0u64;
        for path in &cand.paths {
            let cap = allowed.saturating_sub(read_bytes).saturating_add(1);
            match store.read(path, Some(cap)).await {
                Ok(bytes) => {
                    budget.used = budget.used.saturating_add(bytes.len() as u64);
                    read_bytes = read_bytes.saturating_add(bytes.len() as u64);
                    parts.push(bytes);
                    if read_bytes > allowed {
                        break;
                    }
                }
                Err(e) => {
                    failed = Some(e.to_string());
                    break;
                }
            }
        }
        if failed.is_none() && read_bytes > allowed {
            out.gaps.push(LogGap::CheckpointTooLarge {
                version: cand.version,
                bytes: read_bytes,
                budget: if allowed < limits.max_checkpoint_bytes {
                    budget.limit
                } else {
                    limits.max_checkpoint_bytes
                },
            });
            continue;
        }
        let parsed = match failed {
            Some(message) => Err(message),
            None if cand.is_json => offload.run(move || read_checkpoint_json(parts)).await,
            None => offload.run(move || read_checkpoint_parts(parts)).await,
        };
        match parsed {
            Ok(mut cp) => {
                // V2 checkpoints can reference Parquet sidecar files under
                // `_delta_log/_sidecars/<path>` containing `add` rows.
                let mut sidecar_ok = true;
                let mut total_parts = cand.paths.len() as u32;
                if !cp.sidecar_paths.is_empty() {
                    if cp.sidecar_paths.len() > MAX_HINTED_CHECKPOINT_PARTS as usize {
                        out.gaps.push(LogGap::CheckpointUnreadable {
                            version: cand.version,
                            message: format!(
                                "checkpoint names {} sidecars; at most {MAX_HINTED_CHECKPOINT_PARTS} are read",
                                cp.sidecar_paths.len()
                            ),
                        });
                        sidecar_ok = false;
                    } else if cp.sidecar_paths.iter().any(|p| !safe_log_filename(p)) {
                        out.gaps.push(LogGap::CheckpointUnreadable {
                            version: cand.version,
                            message: "checkpoint names an invalid sidecar path".into(),
                        });
                        sidecar_ok = false;
                    } else {
                        let mut sc_bytes_list = Vec::with_capacity(cp.sidecar_paths.len());
                        let mut sc_err = None;
                        for sc_name in &cp.sidecar_paths {
                            let sc_path = format!("{log_dir}/_sidecars/{sc_name}");
                            let cap = allowed.saturating_sub(read_bytes).saturating_add(1);
                            match store.read(&sc_path, Some(cap)).await {
                                Ok(bytes) => {
                                    budget.used = budget.used.saturating_add(bytes.len() as u64);
                                    read_bytes = read_bytes.saturating_add(bytes.len() as u64);
                                    sc_bytes_list.push(bytes);
                                    if read_bytes > allowed {
                                        break;
                                    }
                                }
                                Err(e) => {
                                    sc_err = Some(e.to_string());
                                    break;
                                }
                            }
                        }
                        if sc_err.is_none() && read_bytes > allowed {
                            out.gaps.push(LogGap::CheckpointTooLarge {
                                version: cand.version,
                                bytes: read_bytes,
                                budget: if allowed < limits.max_checkpoint_bytes {
                                    budget.limit
                                } else {
                                    limits.max_checkpoint_bytes
                                },
                            });
                            sidecar_ok = false;
                        } else if let Some(message) = sc_err {
                            out.gaps.push(LogGap::CheckpointUnreadable {
                                version: cand.version,
                                message,
                            });
                            sidecar_ok = false;
                        } else {
                            total_parts = total_parts.saturating_add(sc_bytes_list.len() as u32);
                            match offload
                                .run(move || read_checkpoint_parts(sc_bytes_list))
                                .await
                            {
                                Ok(sc) => {
                                    cp.files.extend(sc.files);
                                }
                                Err(message) => {
                                    out.gaps.push(LogGap::CheckpointUnreadable {
                                        version: cand.version,
                                        message,
                                    });
                                    sidecar_ok = false;
                                }
                            }
                        }
                    }
                }
                if !sidecar_ok {
                    continue;
                }
                state.files = cp.files;
                state.metadata = cp.metadata;
                state.protocol = cp.protocol;
                base = Some(cand.version);
                out.checkpoint = Some(CheckpointUsed {
                    version: cand.version,
                    parts: total_parts,
                    bytes: read_bytes,
                });
                break;
            }
            Err(message) => {
                out.gaps.push(LogGap::CheckpointUnreadable {
                    version: cand.version,
                    message,
                });
            }
        }
    }

    // Replay JSON commits after the base, or from version 0 without one.
    let start = match base {
        Some(v) => Some(v + 1),
        None if commits.contains_key(&0) => Some(0),
        None => {
            if let Some(oldest) = out.oldest_retained_version {
                out.gaps.push(LogGap::NoReplayBase {
                    oldest_retained: oldest,
                });
            }
            None
        }
    };
    let mut fully_read: BTreeSet<u64> = BTreeSet::new();
    let mut replayed_to = base;
    if let Some(start) = start {
        let mut v = start;
        let mut applied = 0usize;
        loop {
            let entry = commits.get(&v).copied();
            let past_listing = newest_listed.is_none_or(|n| v > n);
            if entry.is_none() && listing.complete && past_listing {
                break; // end of log
            }
            if entry.is_none() && listing.complete {
                out.gaps.push(LogGap::MissingCommit { version: v });
                break;
            }
            if applied >= limits.max_state_commits {
                out.gaps.push(LogGap::StateCommitsCapped {
                    replayed_to: replayed_to.unwrap_or(v.saturating_sub(1)),
                    latest: newest_listed.unwrap_or(v).max(v),
                });
                break;
            }
            if let Some(e) = entry
                && e.size > limits.max_commit_bytes
            {
                out.gaps.push(LogGap::CommitTooLarge {
                    version: v,
                    bytes: e.size,
                    budget: limits.max_commit_bytes,
                });
                break;
            }
            if !budget.allows(entry.map_or(0, |e| e.size)) {
                out.gaps.push(LogGap::ByteBudget {
                    budget: budget.limit,
                });
                break;
            }
            let path = format!("{log_dir}/{}.json", version_name(v));
            let bytes = match store
                .read(&path, Some(limits.max_commit_bytes.saturating_add(1)))
                .await
            {
                Ok(b) => b,
                // Past the listing (it was cut short): only the end of the log
                // if no higher commit version was listed; otherwise it is a mid-log gap.
                Err(ApiError::NotFound { .. })
                    if entry.is_none()
                        && commits.keys().next_back().is_none_or(|&max_v| v > max_v) =>
                {
                    break;
                }
                Err(e) => {
                    out.gaps.push(LogGap::CommitUnreadable {
                        version: v,
                        message: e.to_string(),
                    });
                    break;
                }
            };
            budget.used += bytes.len() as u64;
            if bytes.len() as u64 > limits.max_commit_bytes {
                out.gaps.push(LogGap::CommitTooLarge {
                    version: v,
                    bytes: bytes.len() as u64,
                    budget: limits.max_commit_bytes,
                });
                break;
            }
            let file_time = entry.and_then(|e| e.last_modified);
            let parsed = if bytes.len() >= OFFLOAD_MIN_COMMIT_BYTES {
                offload
                    .run(move || parse_commit(&bytes, v, file_time))
                    .await
            } else {
                parse_commit(&bytes, v, file_time)
            };
            // A commit is applied whole or not at all: one that fails to
            // parse leaves the state at the version before it.
            match parsed {
                Ok(commit) => {
                    state.apply(commit.actions);
                    out.history.push(commit.summary);
                    fully_read.insert(v);
                    replayed_to = Some(v);
                    applied += 1;
                }
                Err(message) => {
                    out.gaps.push(LogGap::CommitUnreadable {
                        version: v,
                        message,
                    });
                    break;
                }
            }
            v += 1;
        }
    }
    out.latest_version = newest_listed.max(replayed_to);
    if let Some(v) = replayed_to {
        out.state_version = Some(v);
        out.metadata = state.metadata.take();
        out.protocol = state.protocol.take();
        out.files = Some(state.stats());
    }

    // History for the rest of the retained log, newest first.
    let unread: Vec<(u64, &LogEntry)> = commits
        .iter()
        .rev()
        .filter(|(v, _)| !fully_read.contains(v))
        .map(|(v, e)| (*v, *e))
        .collect();
    let mut looked_at = 0usize;
    // A commit whose history could not be read is not "read": the history
    // is then incomplete, so nothing is said to be absent from the log.
    let mut history_failed = false;
    for (v, e) in &unread {
        if looked_at >= limits.max_history_commits
            || !budget.allows(limits.history_prefix_bytes.min(e.size))
        {
            break;
        }
        let path = format!("{log_dir}/{}.json", version_name(*v));
        match store.read(&path, Some(limits.history_prefix_bytes)).await {
            Ok(bytes) => {
                budget.used = budget.used.saturating_add(bytes.len() as u64);
                let truncated = (bytes.len() as u64) < e.size;
                out.history
                    .push(history_from_prefix(&bytes, *v, truncated, e.last_modified));
                looked_at += 1;
            }
            Err(err) => {
                // Only the first failure is listed; the rest would repeat it.
                if !history_failed {
                    out.gaps.push(LogGap::CommitUnreadable {
                        version: *v,
                        message: err.to_string(),
                    });
                }
                history_failed = true;
                // Throttled: stop asking. The rest count as not read.
                if matches!(err, ApiError::Throttled { .. }) {
                    break;
                }
                looked_at += 1;
            }
        }
    }
    let skipped = unread.len() - looked_at;
    if skipped > 0 {
        out.gaps.push(LogGap::HistoryCapped { unread: skipped });
    }
    out.history_complete = skipped == 0 && !history_failed && listing.complete;
    out.history.sort_by_key(|c| std::cmp::Reverse(c.version));
    out.state_committed_at = out.state_version.and_then(|sv| {
        out.history
            .iter()
            .find(|c| c.version == sv)
            .and_then(|c| c.timestamp)
            .or_else(|| commits.get(&sv).and_then(|e| e.last_modified))
    });
    out.bytes_read = budget.used;
    Ok(out)
}

enum LastCheckpoint {
    Classic {
        version: u64,
        parts: Option<u32>,
        bytes: Option<u64>,
    },
    V2 {
        version: u64,
        path: Option<String>,
        bytes: Option<u64>,
    },
}

async fn read_last_checkpoint<S: LogStore + ?Sized>(
    store: &S,
    log_dir: &str,
    budget: &mut Budget,
) -> Option<LastCheckpoint> {
    let bytes = store
        .read(&format!("{log_dir}/_last_checkpoint"), Some(64 * 1024))
        .await
        .ok()?;
    budget.used += bytes.len() as u64;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let version = v.get("version")?.as_u64()?;
    if let Some(v2) = v.get("v2Checkpoint").filter(|c| !c.is_null()) {
        let path = v2.get("path").and_then(|p| p.as_str()).map(str::to_string);
        let bytes = v2
            .get("sizeInBytes")
            .or_else(|| v.get("sizeInBytes"))
            .and_then(|s| s.as_u64());
        return Some(LastCheckpoint::V2 {
            version,
            path,
            bytes,
        });
    }
    Some(LastCheckpoint::Classic {
        version,
        parts: v
            .get("parts")
            .and_then(|p| p.as_u64())
            .and_then(|p| u32::try_from(p).ok()),
        bytes: v.get("sizeInBytes").and_then(|s| s.as_u64()),
    })
}

/// Tables under a lakehouse's `Tables` folder: a folder holding
/// `_delta_log` is a table; any other folder is read as a schema whose
/// sub-folders are tables (schema-enabled lakehouses).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TableDiscovery {
    pub tables: Vec<TablePath>,
    /// False when a listing stopped at its budget or a schema folder could
    /// not be listed.
    pub complete: bool,
    /// Schema folders that could not be listed, with the error.
    pub failed_schemas: Vec<(String, String)>,
}

pub async fn discover_tables<S: LogStore + ?Sized>(store: &S) -> Result<TableDiscovery, ApiError> {
    let top = store.list("Tables").await?;
    let mut out = TableDiscovery {
        complete: top.complete,
        ..Default::default()
    };
    for dir in top.entries.iter().filter(|e| e.is_dir) {
        let name = dir.file_name().to_string();
        match store.list(&format!("Tables/{name}")).await {
            Ok(children) => {
                out.complete &= children.complete;
                if children
                    .entries
                    .iter()
                    .any(|c| c.is_dir && c.file_name() == "_delta_log")
                {
                    out.tables.push(TablePath::new(None, &name));
                } else {
                    for t in children.entries.iter().filter(|c| c.is_dir) {
                        out.tables.push(TablePath::new(Some(&name), t.file_name()));
                    }
                }
            }
            Err(e) => {
                out.complete = false;
                out.failed_schemas.push((name, e.to_string()));
            }
        }
    }
    out.tables.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sample_delta::{CheckpointFile, LogBuilder};

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 10, 8, 0, 0).unwrap()
    }

    fn table() -> TablePath {
        TablePath::new(None, "orders")
    }

    #[test]
    fn log_file_names_follow_the_protocol() {
        assert_eq!(
            classify_name("00000000000000000007.json"),
            LogFile::Commit(7)
        );
        assert_eq!(
            classify_name("00000000000000000010.checkpoint.parquet"),
            LogFile::Checkpoint(10)
        );
        assert_eq!(
            classify_name("00000000000000000010.checkpoint.0000000002.0000000003.parquet"),
            LogFile::CheckpointPart {
                version: 10,
                part: 2,
                parts: 3
            }
        );
        assert_eq!(
            classify_name(
                "00000000000000000010.checkpoint.80a083e8-7026-4e79-81be-64bd76c43a11.json"
            ),
            LogFile::UuidCheckpoint {
                version: 10,
                is_json: true
            }
        );
        assert_eq!(classify_name("_last_checkpoint"), LogFile::LastCheckpoint);
        for other in [
            "00000000000000000007.crc",
            "0000000000000000007.json",
            "00000000000000000001.00000000000000000009.compacted.json",
            "00000000000000000010.checkpoint.0000000004.0000000003.parquet",
            "_sidecars",
        ] {
            assert_eq!(classify_name(other), LogFile::Other, "{other}");
        }
    }

    #[tokio::test]
    async fn replays_json_commits_from_version_zero() {
        let mut b = LogBuilder::new("Tables/orders", t0());
        b.create(
            &[("OrderId", "long"), ("Region", "string")],
            &["Region"],
            &[("delta.enableDeletionVectors", "true")],
            (3, 7, &["deletionVectors"], &["deletionVectors"]),
        );
        b.write("WRITE", &[("a.parquet", 10), ("b.parquet", 20)], &[]);
        b.write("DELETE", &[("c.parquet", 40)], &["a.parquet"]);
        let store = b.store();
        let log = read_table_log(&store, &table(), &LogLimits::default())
            .await
            .unwrap();
        assert_eq!(log.latest_version, Some(2));
        assert_eq!(log.state_version, Some(2));
        let files = log.files.unwrap();
        assert_eq!((files.count, files.total_bytes), (2, 60));
        let meta = log.metadata.unwrap();
        assert_eq!(meta.partition_columns, vec!["Region"]);
        assert_eq!(meta.property("delta.enableDeletionVectors"), Some("true"));
        assert_eq!(meta.columns.unwrap().len(), 2);
        assert!(log.protocol.unwrap().has_feature("deletionVectors"));
        assert_eq!(log.history.len(), 3);
        assert_eq!(log.history[0].operation.as_deref(), Some("DELETE"));
        assert_eq!(log.history[0].time_source, Some(TimeSource::CommitInfo));
        assert!(log.history_complete);
        assert!(log.gaps.is_empty(), "{:?}", log.gaps);
        assert_eq!(log.state_committed_at, log.history[0].timestamp);
    }

    #[tokio::test]
    async fn starts_from_a_checkpoint_and_reads_older_history_by_prefix() {
        let mut b = LogBuilder::new("Tables/orders", t0());
        b.create(&[("OrderId", "long")], &[], &[], (1, 2, &[], &[]));
        for i in 0..4 {
            b.write("WRITE", &[(&format!("f{i}.parquet"), 100)], &[]);
        }
        b.checkpoint(CheckpointFile::Single); // at v4
        b.write(
            "OPTIMIZE",
            &[("big.parquet", 400)],
            &["f0.parquet", "f1.parquet"],
        );
        let store = b.store();
        let log = read_table_log(&store, &table(), &LogLimits::default())
            .await
            .unwrap();
        assert_eq!(log.checkpoint.as_ref().map(|c| c.version), Some(4));
        assert_eq!(log.state_version, Some(5));
        let files = log.files.unwrap();
        assert_eq!((files.count, files.total_bytes), (3, 600));
        // v5 replayed in full, v0..v4 read for history only.
        assert_eq!(
            log.history.iter().map(|c| c.version).collect::<Vec<_>>(),
            vec![5, 4, 3, 2, 1, 0]
        );
        assert_eq!(log.history[0].operation.as_deref(), Some("OPTIMIZE"));
        assert!(log.history_complete);
        assert!(log.gaps.is_empty(), "{:?}", log.gaps);
    }

    #[tokio::test]
    async fn deletion_vectors_reconcile_across_checkpoint_and_commits() {
        let mut b = LogBuilder::new("Tables/orders", t0());
        b.create(
            &[("OrderId", "long")],
            &[],
            &[("delta.enableDeletionVectors", "true")],
            (3, 7, &["deletionVectors"], &["deletionVectors"]),
        );
        b.write("WRITE", &[("a.parquet", 10), ("b.parquet", 10)], &[]);
        b.delete_with_dv("a.parquet", 2);
        b.checkpoint(CheckpointFile::Single);
        // Removes a.parquet with the checkpoint's DV, adds it with a new one.
        b.delete_with_dv("a.parquet", 3);
        let log = read_table_log(&b.store(), &table(), &LogLimits::default())
            .await
            .unwrap();
        assert_eq!(log.checkpoint.as_ref().map(|c| c.version), Some(2));
        let files = log.files.unwrap();
        assert_eq!((files.count, files.with_deletion_vectors), (2, 1));
        let p = log.protocol.unwrap();
        assert_eq!(p.reader_features, vec!["deletionVectors"]);
        assert_eq!(p.min_reader_version, Some(3));
    }

    #[tokio::test]
    async fn multi_part_checkpoints_are_read_whole() {
        let mut b = LogBuilder::new("Tables/orders", t0());
        b.create(&[("OrderId", "long")], &[], &[], (1, 2, &[], &[]));
        b.write(
            "WRITE",
            &[("a.parquet", 1), ("b.parquet", 2), ("c.parquet", 3)],
            &[],
        );
        b.checkpoint(CheckpointFile::Parts(2));
        let store = b.store();
        let log = read_table_log(&store, &table(), &LogLimits::default())
            .await
            .unwrap();
        assert_eq!(log.checkpoint.as_ref().map(|c| c.parts), Some(2));
        assert_eq!(log.files.unwrap().count, 3);
        assert!(log.metadata.is_some() && log.protocol.is_some());
    }

    #[tokio::test]
    async fn a_v2_json_checkpoint_and_sidecar_parquet_are_replayed() {
        // Build a Parquet sidecar file using the existing classic checkpoint
        // helper (which writes Parquet rows with `add` columns).
        let mut sc_builder = LogBuilder::new("Tables/tmp", t0());
        sc_builder.create(&[("OrderId", "long")], &[], &[], (3, 7, &[], &[]));
        sc_builder.write(
            "WRITE",
            &[("part-001.parquet", 4096), ("part-002.parquet", 8192)],
            &[],
        );
        sc_builder.checkpoint(CheckpointFile::Single);
        let sc_store = sc_builder.store();
        let sidecar_parquet = sc_store
            .read(
                "Tables/tmp/_delta_log/00000000000000000001.checkpoint.parquet",
                None,
            )
            .await
            .unwrap();

        let mut b = LogBuilder::new("Tables/orders", t0());
        b.create(
            &[("OrderId", "long")],
            &[],
            &[],
            (3, 7, &["v2Checkpoint"], &["v2Checkpoint"]),
        );
        b.write(
            "WRITE",
            &[("part-001.parquet", 4096), ("part-002.parquet", 8192)],
            &[],
        );
        // Remove v0 so replay MUST rely on the V2 checkpoint + sidecar.
        b.remove_raw("00000000000000000000.json");
        let v2_json = concat!(
            "{\"protocol\":{\"minReaderVersion\":3,\"minWriterVersion\":7,\"readerFeatures\":[\"v2Checkpoint\"],\"writerFeatures\":[\"v2Checkpoint\"]}}\n",
            "{\"metaData\":{\"schemaString\":\"{\\\"type\\\":\\\"struct\\\",\\\"fields\\\":[{\\\"name\\\":\\\"OrderId\\\",\\\"type\\\":\\\"long\\\",\\\"nullable\\\":true,\\\"metadata\\\":{}}]}\",\"partitionColumns\":[],\"configuration\":{\"delta.parquet.vorder.enabled\":\"true\"}}}\n",
            "{\"sidecar\":{\"path\":\"sc-0001.parquet\",\"sizeInBytes\":1024,\"modificationTime\":1700000000000}}\n"
        );
        b.put_raw(
            "00000000000000000001.checkpoint.80a083e8-7026-4e79-81be-64bd76c43a11.json",
            v2_json.as_bytes(),
        );
        b.put_raw("_sidecars/sc-0001.parquet", &sidecar_parquet);
        // Commit v2 adds one more file on top of the V2 checkpoint.
        b.write("WRITE", &[("part-003.parquet", 2048)], &[]);
        let store = b.store();
        let log = read_table_log(&store, &table(), &LogLimits::default())
            .await
            .unwrap();
        assert!(log.gaps.is_empty(), "unexpected gaps: {:?}", log.gaps);
        let cp = log.checkpoint.expect("V2 checkpoint should be used");
        assert_eq!(cp.version, 1);
        assert_eq!(cp.parts, 2); // 1 V2 checkpoint + 1 sidecar
        assert_eq!(log.state_version, Some(2));
        let files = log.files.expect("live files should be computed");
        assert_eq!(files.count, 3);
        assert_eq!(files.total_bytes, 4096 + 8192 + 2048);
    }

    #[tokio::test]
    async fn v2_checkpoint_rejects_traversal_sidecar_path() {
        let mut b = LogBuilder::new("Tables/orders", t0());
        b.create(&[("OrderId", "long")], &[], &[], (3, 7, &[], &[]));
        b.write("WRITE", &[("a.parquet", 5)], &[]);
        let bad = "{\"sidecar\":{\"path\":\"../secret.parquet\",\"sizeInBytes\":10}}\n";
        b.put_raw(
            "00000000000000000001.checkpoint.80a083e8-7026-4e79-81be-64bd76c43a11.json",
            bad.as_bytes(),
        );
        let store = b.store();
        let log = read_table_log(&store, &table(), &LogLimits::default())
            .await
            .unwrap();
        assert!(
            log.gaps
                .iter()
                .any(|g| matches!(g, LogGap::CheckpointUnreadable { version: 1, .. }))
        );
        // Falls back to v0 JSON replay cleanly.
        assert_eq!(log.files.unwrap().count, 1);
    }

    #[tokio::test]
    async fn without_a_base_the_live_files_are_not_guessed() {
        let mut b = LogBuilder::new("Tables/orders", t0());
        b.create(&[("OrderId", "long")], &[], &[], (1, 2, &[], &[]));
        b.write("WRITE", &[("a.parquet", 5)], &[]);
        b.write("WRITE", &[("b.parquet", 5)], &[]);
        b.remove_raw("00000000000000000000.json");
        let store = b.store();
        let log = read_table_log(&store, &table(), &LogLimits::default())
            .await
            .unwrap();
        assert_eq!(log.files, None);
        assert_eq!(log.state_version, None);
        assert!(
            log.gaps
                .contains(&LogGap::NoReplayBase { oldest_retained: 1 })
        );
        // History is still read.
        assert_eq!(log.history.len(), 2);
    }

    #[tokio::test]
    async fn the_commit_cap_reports_how_far_replay_got() {
        let mut b = LogBuilder::new("Tables/orders", t0());
        b.create(&[("OrderId", "long")], &[], &[], (1, 2, &[], &[]));
        for i in 0..6 {
            b.write("WRITE", &[(&format!("f{i}.parquet"), 1)], &[]);
        }
        let store = b.store();
        let limits = LogLimits {
            max_state_commits: 3,
            ..LogLimits::default()
        };
        let log = read_table_log(&store, &table(), &limits).await.unwrap();
        assert_eq!(log.state_version, Some(2));
        assert_eq!(log.latest_version, Some(6));
        assert!(log.gaps.contains(&LogGap::StateCommitsCapped {
            replayed_to: 2,
            latest: 6
        }));
        // Newer commits still give their history.
        assert_eq!(log.history[0].version, 6);
        assert!(log.is_partial());
    }

    #[tokio::test]
    async fn a_too_large_checkpoint_is_reported_not_read() {
        let mut b = LogBuilder::new("Tables/orders", t0());
        b.create(&[("OrderId", "long")], &[], &[], (1, 2, &[], &[]));
        b.write("WRITE", &[("a.parquet", 1)], &[]);
        b.checkpoint(CheckpointFile::Single);
        b.remove_raw("00000000000000000000.json");
        let store = b.store();
        let limits = LogLimits {
            max_checkpoint_bytes: 10,
            ..LogLimits::default()
        };
        let log = read_table_log(&store, &table(), &limits).await.unwrap();
        assert!(
            log.gaps
                .iter()
                .any(|g| matches!(g, LogGap::CheckpointTooLarge { version: 1, .. }))
        );
        assert_eq!(log.files, None);
    }

    #[tokio::test]
    async fn column_mapping_keeps_logical_names() {
        let mut b = LogBuilder::new("Tables/orders", t0());
        b.create_with_schema(
            r#"{"type":"struct","fields":[{"name":"Order Id","type":"long","nullable":true,"metadata":{"delta.columnMapping.id":1,"delta.columnMapping.physicalName":"col-5f422f40"}}]}"#,
            &[("delta.columnMapping.mode", "name")],
        );
        let store = b.store();
        let log = read_table_log(&store, &table(), &LogLimits::default())
            .await
            .unwrap();
        let meta = log.metadata.unwrap();
        assert_eq!(meta.column_mapping_mode(), "name");
        assert_eq!(meta.columns.unwrap()[0].name, "Order Id");
    }

    #[tokio::test]
    async fn in_commit_timestamps_win_over_commit_info_time() {
        let mut b = LogBuilder::new("Tables/orders", t0());
        b.put_raw(
            "00000000000000000000.json",
            br#"{"commitInfo":{"inCommitTimestamp":1765353600000,"timestamp":1,"operation":"CREATE TABLE"}}
{"protocol":{"minReaderVersion":1,"minWriterVersion":7,"writerFeatures":["inCommitTimestamp"]}}
{"metaData":{"id":"x","schemaString":"{\"type\":\"struct\",\"fields\":[]}","partitionColumns":[],"configuration":{}}}
"#,
        );
        let log = read_table_log(&b.store(), &table(), &LogLimits::default())
            .await
            .unwrap();
        assert_eq!(log.history[0].time_source, Some(TimeSource::InCommit));
        assert_eq!(log.history[0].timestamp, millis(1_765_353_600_000));
    }

    #[test]
    fn history_from_a_cut_off_prefix_drops_the_partial_line() {
        let bytes = br#"{"commitInfo":{"timestamp":1765353600000,"operation":"OPTIMIZE","operationParameters":{"predicate":"[]","zOrderBy":"[]"}}}
{"add":{"path":"x.parquet","si"#;
        let c = history_from_prefix(bytes, 9, true, None);
        assert_eq!(c.operation.as_deref(), Some("OPTIMIZE"));
        assert_eq!(c.parameters.get("zOrderBy").map(String::as_str), Some("[]"));
        let none = history_from_prefix(br#"{"add":{"path":"x"#, 9, true, None);
        assert_eq!(none.operation, None);
    }

    #[tokio::test]
    async fn discovers_plain_and_schema_enabled_tables() {
        let mut store = MemoryLogStore::new();
        store.put(
            "Tables/orders/_delta_log/00000000000000000000.json",
            b"{}".to_vec(),
            None,
        );
        store.put(
            "Tables/dbo/customers/_delta_log/00000000000000000000.json",
            b"{}".to_vec(),
            None,
        );
        store.put(
            "Tables/sales/returns/_delta_log/00000000000000000000.json",
            b"{}".to_vec(),
            None,
        );
        store.put(
            "Tables/hr/x/_delta_log/00000000000000000000.json",
            b"{}".to_vec(),
            None,
        );
        store.deny("Tables/hr");
        let found = discover_tables(&store).await.unwrap();
        assert_eq!(
            found.tables,
            vec![
                TablePath::new(None, "orders"),
                TablePath::new(Some("dbo"), "customers"),
                TablePath::new(Some("sales"), "returns"),
            ]
        );
        assert!(!found.complete);
        assert_eq!(found.failed_schemas.len(), 1);
        assert_eq!(
            TablePath::new(Some("dbo"), "customers").dir(),
            "Tables/dbo/customers"
        );
    }

    #[tokio::test]
    async fn a_missing_log_folder_is_an_error() {
        let store = MemoryLogStore::new();
        let err = read_table_log(&store, &table(), &LogLimits::default())
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::NotFound { .. }));
    }

    /// A store over [`MemoryLogStore`] that can fail chosen reads, cut the
    /// listing short and records every read as `(path, bytes returned)`.
    #[derive(Default)]
    struct FlakyStore {
        inner: MemoryLogStore,
        /// Reads of a path ending in the text fail with the error.
        fail: Vec<(&'static str, ApiError)>,
        /// Entries whose name contains the text are left out of listings,
        /// which then report `complete: false`.
        hide: Option<&'static str>,
        reads: std::cell::RefCell<Vec<(String, usize)>>,
    }

    impl FlakyStore {
        fn read_paths(&self, containing: &str) -> Vec<String> {
            self.reads
                .borrow()
                .iter()
                .filter(|(p, _)| p.contains(containing))
                .map(|(p, _)| p.rsplit('/').next().unwrap_or(p).to_string())
                .collect()
        }
    }

    #[async_trait::async_trait(?Send)]
    impl LogStore for FlakyStore {
        async fn list(&self, dir: &str) -> Result<LogListing, ApiError> {
            let mut listing = self.inner.list(dir).await?;
            if let Some(hidden) = self.hide {
                listing.entries.retain(|e| !e.file_name().contains(hidden));
                listing.complete = false;
            }
            Ok(listing)
        }

        async fn read(&self, path: &str, prefix: Option<u64>) -> Result<Vec<u8>, ApiError> {
            if let Some((_, e)) = self.fail.iter().find(|(end, _)| path.ends_with(end)) {
                self.reads.borrow_mut().push((path.to_string(), 0));
                return Err(e.clone());
            }
            let bytes = self.inner.read(path, prefix).await?;
            self.reads
                .borrow_mut()
                .push((path.to_string(), bytes.len()));
            Ok(bytes)
        }
    }

    fn server_error() -> ApiError {
        ApiError::Http {
            status: 503,
            error_code: None,
            message: "The server is busy.".into(),
            request_id: None,
        }
    }

    #[test]
    fn checkpoint_part_numbers_beyond_u32_are_not_parts() {
        // 4294967297 is u32::MAX + 2: cast down it would read as part 1 of 1.
        assert_eq!(
            classify_name("00000000000000000010.checkpoint.4294967297.4294967297.parquet"),
            LogFile::Other
        );
        assert_eq!(
            classify_name("00000000000000000010.checkpoint.0000000001.4294967295.parquet"),
            LogFile::CheckpointPart {
                version: 10,
                part: 1,
                parts: u32::MAX
            }
        );
    }

    #[tokio::test]
    async fn corrupt_file_sizes_do_not_overflow_the_total() {
        let mut b = LogBuilder::new("Tables/orders", t0());
        b.put_raw(
            "00000000000000000000.json",
            concat!(
                r#"{"add":{"path":"a.parquet","size":18446744073709551615}}"#,
                "\n",
                r#"{"add":{"path":"b.parquet","size":18446744073709551615}}"#,
                "\n",
                r#"{"add":{"path":"c.parquet","size":7}}"#,
                "\n"
            )
            .as_bytes(),
        );
        let log = read_table_log(&b.store(), &table(), &LogLimits::default())
            .await
            .unwrap();
        let files = log.files.unwrap();
        assert_eq!((files.count, files.total_bytes), (3, u64::MAX));
    }

    #[tokio::test]
    async fn a_commit_with_a_bad_line_is_not_applied_at_all() {
        let mut b = LogBuilder::new("Tables/orders", t0());
        b.create(&[("OrderId", "long")], &[], &[], (1, 2, &[], &[]));
        b.write("WRITE", &[("a.parquet", 100)], &[]);
        // v2: a valid add and remove, a protocol change, then a cut-off line.
        b.put_raw(
            "00000000000000000002.json",
            concat!(
                r#"{"add":{"path":"x.parquet","size":5}}"#,
                "\n",
                r#"{"remove":{"path":"a.parquet"}}"#,
                "\n",
                r#"{"protocol":{"minReaderVersion":3,"minWriterVersion":7}}"#,
                "\n",
                r#"{"add":{"path":"y.parq"#
            )
            .as_bytes(),
        );
        let log = read_table_log(&b.store(), &table(), &LogLimits::default())
            .await
            .unwrap();
        assert!(
            log.gaps
                .iter()
                .any(|g| matches!(g, LogGap::CommitUnreadable { version: 2, .. })),
            "{:?}",
            log.gaps
        );
        // The state is exactly v1: nothing of v2 leaked in.
        assert_eq!(log.state_version, Some(1));
        let files = log.files.unwrap();
        assert_eq!((files.count, files.total_bytes), (1, 100));
        assert_eq!(log.protocol.unwrap().min_reader_version, Some(1));
    }

    #[test]
    fn an_add_without_a_path_fails_the_whole_commit() {
        let text = concat!(
            r#"{"add":{"path":"x.parquet","size":5}}"#,
            "\n",
            r#"{"add":{"size":5}}"#
        );
        let err = parse_commit(text.as_bytes(), 3, None).unwrap_err();
        assert!(err.contains("line 2"), "{err}");
        let ok = parse_commit(
            r#"{"add":{"path":"x.parquet","size":5}}"#.as_bytes(),
            3,
            None,
        )
        .unwrap();
        let mut state = State::default();
        state.apply(ok.actions);
        assert_eq!(state.stats().count, 1);
    }

    /// v0 create, v1 OPTIMIZE, v2 WRITE, checkpoint at v2, v3 WRITE: v3 is
    /// replayed and v2, v1, v0 are read for history only.
    fn log_with_older_history() -> LogBuilder {
        let mut b = LogBuilder::new("Tables/orders", t0());
        b.create(&[("OrderId", "long")], &[], &[], (1, 2, &[], &[]));
        b.write("OPTIMIZE", &[("big.parquet", 400)], &[]);
        b.write("WRITE", &[("a.parquet", 100)], &[]);
        b.checkpoint(CheckpointFile::Single);
        b.write("WRITE", &[("b.parquet", 100)], &[]);
        b
    }

    #[tokio::test]
    async fn a_failed_history_read_is_a_gap_and_the_history_is_not_complete() {
        let store = FlakyStore {
            inner: log_with_older_history().store(),
            fail: vec![("00000000000000000001.json", server_error())],
            ..Default::default()
        };
        let log = read_table_log(&store, &table(), &LogLimits::default())
            .await
            .unwrap();
        assert_eq!(
            log.history.iter().map(|c| c.version).collect::<Vec<_>>(),
            vec![3, 2, 0]
        );
        assert!(!log.history_complete);
        assert!(
            log.gaps
                .iter()
                .any(|g| matches!(g, LogGap::CommitUnreadable { version: 1, .. })),
            "{:?}",
            log.gaps
        );
        // The unread commit was the OPTIMIZE: its absence is not claimed.
        let health = crate::table_health::assess(table(), Ok(log));
        assert_eq!(
            health.last_optimize,
            crate::table_health::LastOp::NotInCommitsRead { read: 3 }
        );
        assert!(
            !health
                .findings
                .contains(&crate::table_health::HealthFinding::NoOptimizeInLog)
        );
        assert!(health.is_partial());
    }

    #[tokio::test]
    async fn a_throttled_history_read_stops_the_history() {
        let store = FlakyStore {
            inner: log_with_older_history().store(),
            fail: vec![(
                "00000000000000000002.json",
                ApiError::Throttled {
                    retry_after_secs: Some(30),
                    message: "Too many requests.".into(),
                },
            )],
            ..Default::default()
        };
        let log = read_table_log(&store, &table(), &LogLimits::default())
            .await
            .unwrap();
        // v3 replayed, v2 throttled, v1 and v0 never asked for.
        assert_eq!(
            store.read_paths(".json"),
            vec!["00000000000000000003.json", "00000000000000000002.json"]
        );
        assert!(!log.history_complete);
        assert!(log.gaps.contains(&LogGap::HistoryCapped { unread: 3 }));
        assert!(
            log.gaps
                .iter()
                .any(|g| matches!(g, LogGap::CommitUnreadable { version: 2, .. }))
        );
    }

    /// Five files, a four-part checkpoint at v5 that the listing does not
    /// show, and a `_last_checkpoint` naming `parts` parts.
    fn hinted_multi_part_log(hint: &str) -> (FlakyStore, u64) {
        let mut b = LogBuilder::new("Tables/orders", t0());
        b.create(&[("OrderId", "long")], &[], &[], (1, 2, &[], &[]));
        for i in 0..5 {
            b.write("WRITE", &[(&format!("f{i}.parquet"), 100)], &[]);
        }
        b.checkpoint(CheckpointFile::Parts(4));
        let version = b.next_version() - 1;
        b.put_raw("_last_checkpoint", hint.as_bytes());
        let store = FlakyStore {
            inner: b.store(),
            hide: Some(".checkpoint."),
            ..Default::default()
        };
        (store, version)
    }

    #[tokio::test]
    async fn a_hinted_multi_part_checkpoint_is_read_when_it_fits() {
        let (store, version) = hinted_multi_part_log(r#"{"version":5,"parts":4}"#);
        let log = read_table_log(&store, &table(), &LogLimits::default())
            .await
            .unwrap();
        assert_eq!(version, 5);
        let used = log.checkpoint.unwrap();
        assert_eq!((used.version, used.parts), (5, 4));
        assert_eq!(log.files.unwrap().count, 5);
        assert_eq!(store.read_paths(".checkpoint.").len(), 4);
    }

    #[tokio::test]
    async fn a_hinted_checkpoint_without_a_size_stops_at_the_byte_budget() {
        let (store, _) = hinted_multi_part_log(r#"{"version":5,"parts":4}"#);
        let first = "Tables/orders/_delta_log/00000000000000000005.checkpoint.0000000001.0000000004.parquet";
        let first_len = store.inner.read(first, None).await.unwrap().len() as u64;
        let limits = LogLimits {
            max_checkpoint_bytes: first_len + 1,
            ..LogLimits::default()
        };
        let log = read_table_log(&store, &table(), &limits).await.unwrap();
        assert!(
            log.gaps.contains(&LogGap::CheckpointTooLarge {
                version: 5,
                bytes: first_len + 2,
                budget: first_len + 1
            }),
            "{:?}",
            log.gaps
        );
        assert_eq!(log.checkpoint, None);
        // Part 1 whole, two bytes of part 2, parts 3 and 4 never asked for.
        let reads = store.reads.borrow();
        let checkpoint_reads: Vec<usize> = reads
            .iter()
            .filter(|(p, _)| p.contains(".checkpoint."))
            .map(|(_, n)| *n)
            .collect();
        assert_eq!(checkpoint_reads, vec![first_len as usize, 2]);
    }

    #[tokio::test]
    async fn a_hint_naming_too_many_parts_builds_no_paths() {
        let (store, _) = hinted_multi_part_log(r#"{"version":5,"parts":4000000000}"#);
        let log = read_table_log(&store, &table(), &LogLimits::default())
            .await
            .unwrap();
        assert!(
            log.gaps
                .iter()
                .any(|g| matches!(g, LogGap::CheckpointUnreadable { version: 5, .. })),
            "{:?}",
            log.gaps
        );
        assert!(store.read_paths(".checkpoint.").is_empty());
        // Version 0 is still retained, so the JSON commits give the state.
        assert_eq!(log.checkpoint, None);
        assert_eq!(log.files.unwrap().count, 5);
    }

    /// Runs the work where it is called and counts the calls.
    #[derive(Default)]
    struct CountingOffload(std::cell::Cell<usize>);

    impl Offload for CountingOffload {
        fn run<R: Send + 'static>(
            &self,
            work: impl FnOnce() -> R + Send + 'static,
        ) -> impl Future<Output = R> {
            self.0.set(self.0.get() + 1);
            std::future::ready(work())
        }
    }

    #[tokio::test]
    async fn checkpoint_decoding_and_large_commits_go_through_the_offload() {
        let mut b = log_with_older_history();
        // One commit past the size where parsing is handed off.
        let mut big = String::new();
        let mut i = 0;
        while big.len() < OFFLOAD_MIN_COMMIT_BYTES {
            big.push_str(&format!(
                "{{\"add\":{{\"path\":\"bulk-{i:08}.parquet\",\"size\":1}}}}\n"
            ));
            i += 1;
        }
        b.put_raw("00000000000000000004.json", big.as_bytes());
        let offload = CountingOffload::default();
        let with = read_table_log_with(&b.store(), &table(), &LogLimits::default(), &offload)
            .await
            .unwrap();
        // The checkpoint and the large v4; the small v3 is parsed in place.
        assert_eq!(offload.0.get(), 2);
        assert_eq!(with.state_version, Some(4));
        let inline = read_table_log(&b.store(), &table(), &LogLimits::default())
            .await
            .unwrap();
        assert_eq!(with, inline);
    }
}
