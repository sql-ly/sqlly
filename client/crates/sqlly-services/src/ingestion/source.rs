//! Source readers: relational queries through the streaming query port,
//! CSV/JSON Lines/Parquet through the Lance transfer reader, and local text
//! documents. Every reader returns the same [`SourceSnapshot`]: normalized,
//! hashed records with secret-looking and redacted fields already handled.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::{
    Array, BooleanArray, Float32Array, Float64Array, Int8Array, Int16Array, Int32Array, Int64Array,
    LargeStringArray, StringArray, StringViewArray, UInt8Array, UInt16Array, UInt32Array,
    UInt64Array,
};
use chrono::{DateTime, Utc};
use datafusion::arrow::util::display::array_value_to_string;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlly_core::{
    CellValue, ConnectionKind, ConnectionProfile, DatabaseType, SecretProvider, SecretRef,
};
use sqlly_lance::{
    CancellationToken, ImportInspectionOptions, ImportOptions, ImportReview, MutationIntent,
    RecordBatch, RejectionPolicy, TransferFormat, inspect_import, plan_import,
};

use super::IngestionError;
use super::checkpoint::IngestionCheckpoint;
use super::chunking::normalize_text;
use super::config::{
    ConnectionRef, FieldMapping, FileFormat, PipelineConfig, SourceConfig, resolve,
};
use super::lineage::sha256_hex;
use crate::query::{QueryEvent, QueryExecutor};
use futures::StreamExt;

pub const REDACTED: &str = "[REDACTED]";
pub const MAX_DOCUMENT_BYTES: u64 = 8 * 1024 * 1024;
const MAX_REJECTION_DETAILS: usize = 200;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceRecord {
    /// `business_id`, unique within the snapshot.
    pub source_id: String,
    pub text: String,
    pub metadata: BTreeMap<String, Value>,
    pub source_timestamp: Option<String>,
    /// SHA-256 over normalized text plus approved metadata.
    pub content_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedRecord {
    pub position: u64,
    pub source_id: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnClassification {
    pub name: String,
    pub secret_like: bool,
    pub approved: bool,
    pub redacted: bool,
    pub mapped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseReadOnlyMode {
    /// `PRAGMA query_only` around the statement (SQLite).
    QueryOnlyPragma,
    /// A server read-only transaction (PostgreSQL, MySQL, Oracle).
    ReadOnlyTransaction,
    /// No server read-only mode; the batch runs in an always-rolled-back
    /// transaction behind a screen for effects a rollback cannot undo.
    RollbackWrapped,
    /// Only the SELECT-only parser gate applies for this engine.
    ParserGateOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadOnlyEvidence {
    pub select_only_gate: bool,
    pub database_mode: DatabaseReadOnlyMode,
    pub engine: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceSnapshot {
    pub kind: String,
    /// Connection identity or file/root path; never credentials.
    pub identity: String,
    /// Client clock when reading started. Not a database snapshot-isolation
    /// guarantee: rows changed during the read may or may not be included.
    pub snapshot_time: DateTime<Utc>,
    pub records: Vec<SourceRecord>,
    pub columns: Vec<ColumnClassification>,
    /// True when `max_records` cut the read short; delete propagation is
    /// refused for a truncated snapshot.
    pub truncated: bool,
    pub rejected_count: u64,
    pub rejected: Vec<RejectedRecord>,
    pub read_only: Option<ReadOnlyEvidence>,
}

impl SourceSnapshot {
    pub fn fingerprint(&self) -> String {
        let mut pairs: Vec<(&str, &str)> = self
            .records
            .iter()
            .map(|record| (record.source_id.as_str(), record.content_hash.as_str()))
            .collect();
        pairs.sort_unstable_by(|a, b| {
            a.0.as_bytes()
                .iter()
                .chain(std::iter::once(&0x1f_u8))
                .chain(a.1.as_bytes())
                .cmp(
                    b.0.as_bytes()
                        .iter()
                        .chain(std::iter::once(&0x1f_u8))
                        .chain(b.1.as_bytes()),
                )
        });
        let mut hasher = Sha256::new();
        for (index, (id, hash)) in pairs.iter().enumerate() {
            if index > 0 {
                hasher.update(b"\n");
            }
            hasher.update(id.as_bytes());
            hasher.update([0x1f]);
            hasher.update(hash.as_bytes());
        }
        crate::lance_util::encode_hex_lower(&hasher.finalize())
    }
}

/// Column-name heuristics for values that should never leave the database
/// by accident. Advisory: a match is excluded unless approved by name.
pub fn is_secret_like(column: &str) -> bool {
    let lowered = column.to_ascii_lowercase();
    let compact: String = lowered
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    const CONTAINS: &[&str] = &[
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "apikey",
        "accesskey",
        "privatekey",
        "secretkey",
        "credential",
        "socialsecurity",
        "creditcard",
        "cardnumber",
        "sessionid",
        "authkey",
        "signingkey",
    ];
    if CONTAINS.iter().any(|needle| compact.contains(needle)) {
        return true;
    }
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    words.iter().any(|word| {
        matches!(
            *word,
            "pwd" | "pin" | "salt" | "otp" | "ssn" | "cvv" | "iban"
        )
    }) || words.as_slice() == ["key"]
}

pub fn classify_columns(names: &[String], mapping: &FieldMapping) -> Vec<ColumnClassification> {
    let mapped = mapped_columns(mapping);
    names
        .iter()
        .map(|name| ColumnClassification {
            name: name.clone(),
            secret_like: is_secret_like(name),
            approved: mapping.approved_secret_columns.contains(name),
            redacted: mapping.redact_columns.contains(name),
            mapped: mapped.contains(name.as_str()),
        })
        .collect()
}

fn mapped_columns(mapping: &FieldMapping) -> BTreeSet<&str> {
    let mut names: BTreeSet<&str> = mapping.text_columns.iter().map(String::as_str).collect();
    names.extend(mapping.metadata_columns.iter().map(String::as_str));
    names.insert(mapping.id_column.as_str());
    if let Some(column) = &mapping.timestamp_column {
        names.insert(column.as_str());
    }
    names
}

/// Refuse a mapping that would read a secret-looking column it was not
/// explicitly approved for (redacted columns are never read, so they pass).
pub fn check_secret_columns(mapping: &FieldMapping) -> Result<(), IngestionError> {
    for name in mapped_columns(mapping) {
        if is_secret_like(name)
            && !mapping.approved_secret_columns.iter().any(|c| c == name)
            && !mapping.redact_columns.iter().any(|c| c == name)
        {
            return Err(IngestionError::SecretColumnNotApproved(name.to_owned()));
        }
    }
    Ok(())
}

/// The profile a relational source is read with: SELECT-only gate plus the
/// database's own read-only mode. Saved connections come from the host.
pub fn read_only_profile(
    connection: &ConnectionRef,
    base_dir: &Path,
    saved: Option<&ConnectionProfile>,
) -> Result<ConnectionProfile, IngestionError> {
    let mut profile = match connection {
        ConnectionRef::Saved { connection_id } => saved.cloned().ok_or_else(|| {
            IngestionError::InvalidConfig(format!(
                "saved connection {connection_id} was not provided by the host"
            ))
        })?,
        ConnectionRef::SqliteFile { path } => {
            let path = resolve(base_dir, path);
            if !path.is_file() {
                return Err(IngestionError::Source(format!(
                    "SQLite source {} does not exist",
                    path.display()
                )));
            }
            let mut profile = ConnectionProfile::sql_login(
                "ingestion-source",
                path.to_string_lossy().as_ref(),
                "",
                SecretRef {
                    provider: SecretProvider::InMemory,
                    key: String::new(),
                },
            );
            profile.database_type = DatabaseType::Sqlite;
            profile
        }
    };
    profile.block_all_but_select = true;
    profile.enforce_read_only = true;
    Ok(profile)
}

pub fn read_only_evidence(database_type: DatabaseType) -> ReadOnlyEvidence {
    let database_mode = match database_type.connection_kind() {
        ConnectionKind::SqliteFile => DatabaseReadOnlyMode::QueryOnlyPragma,
        ConnectionKind::PostgresWire | ConnectionKind::MySqlWire | ConnectionKind::OracleNet => {
            DatabaseReadOnlyMode::ReadOnlyTransaction
        }
        ConnectionKind::ClickHouseHttp | ConnectionKind::Resp | ConnectionKind::DocStore => {
            DatabaseReadOnlyMode::ParserGateOnly
        }
        _ => DatabaseReadOnlyMode::RollbackWrapped,
    };
    ReadOnlyEvidence {
        select_only_gate: true,
        database_mode,
        engine: format!("{database_type:?}"),
    }
}

/// Accumulates rows into records, applying mapping, redaction and rejection.
struct RecordBuilder<'a> {
    mapping: &'a FieldMapping,
    redacted: HashSet<&'a str>,
    max_records: usize,
    accepted_count: usize,
    seen_ids: BTreeSet<String>,
    records: Vec<SourceRecord>,
    rejected: Vec<RejectedRecord>,
    rejected_count: u64,
    position: u64,
    truncated: bool,
}

/// Column indices resolved once per schema for fast indexed reads.
struct MappedColumnIndices {
    id: Option<usize>,
    text: Vec<Option<usize>>,
    metadata: Vec<Option<usize>>,
    timestamp: Option<usize>,
}

impl MappedColumnIndices {
    fn from_names(columns: &[String], mapping: &FieldMapping) -> Self {
        let find = |name: &str| columns.iter().position(|c| c == name);
        Self {
            id: find(&mapping.id_column),
            text: mapping.text_columns.iter().map(|c| find(c)).collect(),
            metadata: mapping.metadata_columns.iter().map(|c| find(c)).collect(),
            timestamp: mapping.timestamp_column.as_deref().and_then(find),
        }
    }

    fn from_schema(schema: &sqlly_lance::Schema, mapping: &FieldMapping) -> Self {
        let find = |name: &str| schema.index_of(name).ok();
        Self {
            id: find(&mapping.id_column),
            text: mapping.text_columns.iter().map(|c| find(c)).collect(),
            metadata: mapping.metadata_columns.iter().map(|c| find(c)).collect(),
            timestamp: mapping.timestamp_column.as_deref().and_then(find),
        }
    }
}

impl<'a> RecordBuilder<'a> {
    fn new(mapping: &'a FieldMapping, max_records: usize) -> Self {
        let redacted = mapping.redact_columns.iter().map(String::as_str).collect();
        Self {
            mapping,
            redacted,
            max_records,
            accepted_count: 0,
            seen_ids: BTreeSet::new(),
            records: Vec::new(),
            rejected: Vec::new(),
            rejected_count: 0,
            position: 0,
            truncated: false,
        }
    }

    fn drain_records(&mut self) -> (Vec<SourceRecord>, Vec<RejectedRecord>, u64) {
        let records = std::mem::take(&mut self.records);
        let rejected = std::mem::take(&mut self.rejected);
        let rejected_count = std::mem::take(&mut self.rejected_count);
        (records, rejected, rejected_count)
    }

    fn reject(&mut self, source_id: Option<String>, reason: impl Into<String>) {
        self.rejected_count += 1;
        if self.rejected.len() < MAX_REJECTION_DETAILS {
            self.rejected.push(RejectedRecord {
                position: self.position,
                source_id,
                reason: reason.into(),
            });
        }
    }

    fn push_extracted(
        &mut self,
        raw_id: Option<String>,
        text_parts: Vec<String>,
        metadata: BTreeMap<String, Value>,
        source_timestamp: Option<String>,
    ) -> bool {
        self.position += 1;
        if self.accepted_count >= self.max_records {
            self.truncated = true;
            return false;
        }
        let id = match raw_id {
            Some(id) if !id.trim().is_empty() => id.trim().to_owned(),
            _ => {
                self.reject(
                    None,
                    format!("missing id column `{}`", self.mapping.id_column),
                );
                return true;
            }
        };
        if !self.seen_ids.insert(id.clone()) {
            self.reject(Some(id), "duplicate id in source snapshot");
            return true;
        }
        let text = normalize_text(&text_parts.join("\n\n"));
        if text.is_empty() || text == REDACTED {
            self.reject(Some(id), "no text in the mapped text columns");
            return true;
        }
        let content_hash = content_hash(&text, &metadata);
        self.accepted_count += 1;
        self.records.push(SourceRecord {
            source_id: id,
            text,
            metadata,
            source_timestamp,
            content_hash,
        });
        true
    }

    /// Returns false once the record limit is reached.
    fn push_cells(&mut self, row: &[CellValue], indices: &MappedColumnIndices) -> bool {
        let mapping = self.mapping;
        let raw_id = indices
            .id
            .and_then(|idx| row.get(idx))
            .and_then(cell_to_text);
        let mut text_parts = Vec::with_capacity(mapping.text_columns.len());
        for (column, &col_idx) in mapping.text_columns.iter().zip(&indices.text) {
            if self.redacted.contains(column.as_str()) {
                text_parts.push(REDACTED.to_owned());
            } else if let Some(text) = col_idx.and_then(|idx| row.get(idx)).and_then(cell_to_text) {
                text_parts.push(text);
            }
        }
        let mut metadata = BTreeMap::new();
        for (column, &col_idx) in mapping.metadata_columns.iter().zip(&indices.metadata) {
            let value = if self.redacted.contains(column.as_str()) {
                Value::String(REDACTED.to_owned())
            } else {
                col_idx
                    .and_then(|idx| row.get(idx))
                    .map(cell_to_json)
                    .unwrap_or(Value::Null)
            };
            metadata.insert(column.clone(), value);
        }
        let source_timestamp = indices
            .timestamp
            .and_then(|idx| row.get(idx))
            .and_then(cell_to_text);
        self.push_extracted(raw_id, text_parts, metadata, source_timestamp)
    }

    /// Returns false once the record limit is reached.
    fn push_arrow_row(
        &mut self,
        batch: &RecordBatch,
        row: usize,
        indices: &MappedColumnIndices,
    ) -> Result<bool, IngestionError> {
        let mapping = self.mapping;
        let raw_id = match indices.id {
            Some(idx) => arrow_cell_to_text(batch.column(idx).as_ref(), row)?,
            None => None,
        };
        let mut text_parts = Vec::with_capacity(mapping.text_columns.len());
        for (column, &col_idx) in mapping.text_columns.iter().zip(&indices.text) {
            if self.redacted.contains(column.as_str()) {
                text_parts.push(REDACTED.to_owned());
            } else if let Some(idx) = col_idx
                && let Some(text) = arrow_cell_to_text(batch.column(idx).as_ref(), row)?
            {
                text_parts.push(text);
            }
        }
        let mut metadata = BTreeMap::new();
        for (column, &col_idx) in mapping.metadata_columns.iter().zip(&indices.metadata) {
            let value = if self.redacted.contains(column.as_str()) {
                Value::String(REDACTED.to_owned())
            } else if let Some(idx) = col_idx {
                arrow_cell_to_json(batch.column(idx).as_ref(), row)?
            } else {
                Value::Null
            };
            metadata.insert(column.clone(), value);
        }
        let source_timestamp = match indices.timestamp {
            Some(idx) => arrow_cell_to_text(batch.column(idx).as_ref(), row)?,
            None => None,
        };
        Ok(self.push_extracted(raw_id, text_parts, metadata, source_timestamp))
    }

    /// Returns false once the record limit is reached.
    fn push(&mut self, row: &BTreeMap<String, Value>) -> bool {
        let mapping = self.mapping;
        let raw_id = row.get(&mapping.id_column).and_then(value_text);
        let mut text_parts = Vec::with_capacity(mapping.text_columns.len());
        for column in &mapping.text_columns {
            if self.redacted.contains(column.as_str()) {
                text_parts.push(REDACTED.to_owned());
            } else if let Some(text) = row.get(column).and_then(value_text) {
                text_parts.push(text);
            }
        }
        let metadata: BTreeMap<String, Value> = mapping
            .metadata_columns
            .iter()
            .map(|column| {
                let value = if self.redacted.contains(column.as_str()) {
                    Value::String(REDACTED.to_owned())
                } else {
                    row.get(column).cloned().unwrap_or(Value::Null)
                };
                (column.clone(), value)
            })
            .collect();
        let source_timestamp = mapping
            .timestamp_column
            .as_ref()
            .and_then(|column| row.get(column))
            .and_then(value_text);
        self.push_extracted(raw_id, text_parts, metadata, source_timestamp)
    }
}

fn cell_to_text(cell: &CellValue) -> Option<String> {
    match cell {
        CellValue::Null => None,
        CellValue::String(text) => Some(text.clone()),
        CellValue::Bool(value) => Some(value.to_string()),
        CellValue::I64(value) => Some(value.to_string()),
        CellValue::F64(value) => serde_json::Number::from_f64(*value).map(|n| n.to_string()),
        CellValue::Bytes(bytes) => Some(format!("<{} bytes>", bytes.len())),
    }
}

fn arrow_cell_to_json(column: &dyn Array, row: usize) -> Result<Value, IngestionError> {
    if column.is_null(row) {
        return Ok(Value::Null);
    }
    let any = column.as_any();
    if let Some(a) = any.downcast_ref::<StringArray>() {
        return Ok(Value::String(a.value(row).to_owned()));
    }
    if let Some(a) = any.downcast_ref::<LargeStringArray>() {
        return Ok(Value::String(a.value(row).to_owned()));
    }
    if let Some(a) = any.downcast_ref::<StringViewArray>() {
        return Ok(Value::String(a.value(row).to_owned()));
    }
    if let Some(a) = any.downcast_ref::<Int64Array>() {
        return Ok(Value::from(a.value(row)));
    }
    if let Some(a) = any.downcast_ref::<Int32Array>() {
        return Ok(Value::from(a.value(row)));
    }
    if let Some(a) = any.downcast_ref::<Int16Array>() {
        return Ok(Value::from(a.value(row)));
    }
    if let Some(a) = any.downcast_ref::<Int8Array>() {
        return Ok(Value::from(a.value(row)));
    }
    if let Some(a) = any.downcast_ref::<UInt64Array>() {
        return Ok(Value::from(a.value(row)));
    }
    if let Some(a) = any.downcast_ref::<UInt32Array>() {
        return Ok(Value::from(a.value(row)));
    }
    if let Some(a) = any.downcast_ref::<UInt16Array>() {
        return Ok(Value::from(a.value(row)));
    }
    if let Some(a) = any.downcast_ref::<UInt8Array>() {
        return Ok(Value::from(a.value(row)));
    }
    if let Some(a) = any.downcast_ref::<Float64Array>() {
        let v = a.value(row);
        return Ok(serde_json::Number::from_f64(v)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(v.to_string())));
    }
    if let Some(a) = any.downcast_ref::<Float32Array>() {
        let v = f64::from(a.value(row));
        return Ok(serde_json::Number::from_f64(v)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(a.value(row).to_string())));
    }
    if let Some(a) = any.downcast_ref::<BooleanArray>() {
        return Ok(Value::Bool(a.value(row)));
    }
    let text = array_value_to_string(column, row)
        .map_err(|error| IngestionError::Source(error.to_string()))?;
    Ok(Value::String(text))
}

fn arrow_cell_to_text(column: &dyn Array, row: usize) -> Result<Option<String>, IngestionError> {
    if column.is_null(row) {
        return Ok(None);
    }
    if let Some(text) = crate::lance_util::ScalarIdReader::from_array(column).get_string(row) {
        return Ok(Some(text));
    }
    array_value_to_string(column, row)
        .map(Some)
        .map_err(|error| IngestionError::Source(error.to_string()))
}

pub fn content_hash(text: &str, metadata: &BTreeMap<String, Value>) -> String {
    let metadata = serde_json::to_string(metadata).expect("metadata serializes");
    sha256_hex(format!("{text}\u{1e}{metadata}").as_bytes())
}

fn value_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

pub fn cell_to_json(cell: &CellValue) -> Value {
    match cell {
        CellValue::Null => Value::Null,
        CellValue::Bool(value) => Value::Bool(*value),
        CellValue::I64(value) => Value::from(*value),
        CellValue::F64(value) => serde_json::Number::from_f64(*value)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        CellValue::String(text) => Value::String(text.clone()),
        CellValue::Bytes(bytes) => Value::String(format!("<{} bytes>", bytes.len())),
    }
}

/// Parsed and validated `s3://bucket/prefix` URI for S3 Parquet sources.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct S3ParquetUri {
    pub bucket: String,
    pub prefix: String,
}

impl S3ParquetUri {
    pub fn is_s3_uri(uri: &str) -> bool {
        uri.trim().starts_with("s3://")
    }

    pub fn parse(uri: &str) -> Result<Self, IngestionError> {
        let trimmed = uri.trim();
        let Some(rest) = trimmed.strip_prefix("s3://") else {
            return Err(IngestionError::InvalidConfig(format!(
                "expected an s3:// URI, got `{trimmed}`"
            )));
        };
        let (bucket, raw_prefix) = match rest.split_once('/') {
            Some((bucket, prefix)) => (bucket, prefix),
            None => (rest, ""),
        };
        validate_s3_bucket(bucket)?;
        let prefix = raw_prefix.trim_start_matches('/').to_owned();
        if prefix.chars().any(|c| c.is_control()) {
            return Err(IngestionError::InvalidConfig(format!(
                "S3 prefix in `{trimmed}` contains control characters"
            )));
        }
        if prefix.split('/').any(|seg| seg == "..") {
            return Err(IngestionError::InvalidConfig(format!(
                "S3 prefix in `{trimmed}` must not contain `..` traversal segments"
            )));
        }
        Ok(Self {
            bucket: bucket.to_owned(),
            prefix,
        })
    }

    pub fn canonical_uri(&self) -> String {
        if self.prefix.is_empty() {
            format!("s3://{}", self.bucket)
        } else {
            format!("s3://{}/{}", self.bucket, self.prefix)
        }
    }
}

fn validate_s3_bucket(bucket: &str) -> Result<(), IngestionError> {
    if bucket.len() < 3 || bucket.len() > 63 {
        return Err(IngestionError::InvalidConfig(format!(
            "S3 bucket name `{bucket}` must be 3..=63 characters"
        )));
    }
    if bucket.starts_with('.')
        || bucket.ends_with('.')
        || bucket.starts_with('-')
        || bucket.ends_with('-')
        || bucket.contains("..")
    {
        return Err(IngestionError::InvalidConfig(format!(
            "S3 bucket name `{bucket}` has invalid leading, trailing, or consecutive punctuation"
        )));
    }
    if !bucket
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
    {
        return Err(IngestionError::InvalidConfig(format!(
            "S3 bucket name `{bucket}` must use lowercase ASCII letters, digits, '-' or '.'"
        )));
    }
    Ok(())
}

/// Metadata describing a single source file or object for checkpointing and
/// incremental sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFileMeta {
    pub source_key: String,
    pub mtime_unix_secs: Option<i64>,
    pub size_bytes: Option<u64>,
    pub content_hash: Option<String>,
}

/// A bounded batch of normalized records emitted by [`stream_source`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceBatch {
    pub source_key: String,
    pub source_meta: SourceFileMeta,
    pub records: Vec<SourceRecord>,
    /// Cumulative number of records emitted for `source_key` after this batch.
    pub row_offset: u64,
    pub is_final_for_source: bool,
    pub rejected_count: u64,
    pub rejected: Vec<RejectedRecord>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SourceStreamEvent {
    /// A source file/object matched the checkpoint and was skipped without
    /// reading or re-embedding.
    SkippedUnchanged {
        source_key: String,
        previous_rows: u64,
    },
    /// Column classifications discovered once the source schema is inspected.
    Columns(Vec<ColumnClassification>),
    /// A bounded batch of records ready for chunking, embedding, and flushing.
    Batch(SourceBatch),
}

pub struct SourceStreamInit {
    pub kind: String,
    pub identity: String,
    pub snapshot_time: DateTime<Utc>,
    pub read_only: Option<ReadOnlyEvidence>,
    pub rx: tokio::sync::mpsc::Receiver<Result<SourceStreamEvent, IngestionError>>,
}

/// Inputs a source reader may need beyond the configuration.
#[derive(Clone, Default)]
pub struct SourceEnvironment {
    pub queries: Option<Arc<dyn QueryExecutor>>,
    /// The resolved profile for a `saved` connection reference.
    pub saved_profile: Option<ConnectionProfile>,
}

pub async fn read_source(
    config: &PipelineConfig,
    base_dir: &Path,
    env: &SourceEnvironment,
    cancel: &CancellationToken,
) -> Result<SourceSnapshot, IngestionError> {
    let snapshot_time = Utc::now();
    match &config.source {
        SourceConfig::Relational {
            connection,
            query,
            max_records,
        } => {
            check_secret_columns(&config.mapping)?;
            let queries = env.queries.clone().ok_or_else(|| {
                IngestionError::InvalidConfig("relational sources need a query executor".into())
            })?;
            let profile = read_only_profile(connection, base_dir, env.saved_profile.as_ref())?;
            let mut builder = RecordBuilder::new(&config.mapping, *max_records);
            let columns =
                read_relational(queries.as_ref(), &profile, query, &mut builder, cancel).await?;
            Ok(finish(
                builder,
                "relational",
                connection.identity(base_dir),
                snapshot_time,
                classify_columns(&columns, &config.mapping),
                Some(read_only_evidence(profile.database_type)),
            ))
        }
        SourceConfig::File {
            root,
            path,
            format,
            max_records,
        } => {
            check_secret_columns(&config.mapping)?;
            let root = resolve(base_dir, root);
            let path = path.clone();
            let format = *format;
            let max_records = *max_records;
            let mapping = config.mapping.clone();
            let cancel = cancel.clone();
            tokio::task::spawn_blocking(move || {
                let mut builder = RecordBuilder::new(&mapping, max_records);
                let columns = read_file(&root, &path, format, &mut builder, &cancel)?;
                Ok(finish(
                    builder,
                    "file",
                    root.join(&path).display().to_string(),
                    snapshot_time,
                    classify_columns(&columns, &mapping),
                    None,
                ))
            })
            .await
            .map_err(|err| IngestionError::Source(format!("file source worker failed: {err}")))?
        }
        SourceConfig::Documents {
            root,
            extensions,
            max_records,
        } => {
            let root = resolve(base_dir, root);
            let extensions = extensions.clone();
            let max_records = *max_records;
            let cancel = cancel.clone();
            tokio::task::spawn_blocking(move || {
                let mapping = FieldMapping {
                    id_column: "path".into(),
                    text_columns: vec!["text".into()],
                    metadata_columns: vec!["path".into(), "extension".into(), "bytes".into()],
                    timestamp_column: Some("modified".into()),
                    ..FieldMapping::default()
                };
                let mut builder = RecordBuilder::new(&mapping, max_records);
                read_documents(&root, &extensions, &mut builder, &cancel)?;
                Ok(finish(
                    builder,
                    "documents",
                    root.display().to_string(),
                    snapshot_time,
                    Vec::new(),
                    None,
                ))
            })
            .await
            .map_err(|err| {
                IngestionError::Source(format!("documents source worker failed: {err}"))
            })?
        }
        SourceConfig::Parquet {
            uri,
            batch_size,
            max_records,
        } => {
            check_secret_columns(&config.mapping)?;
            if S3ParquetUri::is_s3_uri(uri) {
                return Err(IngestionError::ApprovalRequired(
                    "reading s3:// Parquet sources requires streaming mode with network approval"
                        .into(),
                ));
            }
            let target = resolve(base_dir, Path::new(uri));
            let batch_size = *batch_size;
            let max_records = *max_records;
            let mapping = config.mapping.clone();
            let cancel = cancel.clone();
            tokio::task::spawn_blocking(move || {
                let mut builder = RecordBuilder::new(&mapping, max_records);
                let columns = read_local_parquet_path(&target, batch_size, &mut builder, &cancel)?;
                Ok(finish(
                    builder,
                    "parquet",
                    target.display().to_string(),
                    snapshot_time,
                    classify_columns(&columns, &mapping),
                    None,
                ))
            })
            .await
            .map_err(|err| IngestionError::Source(format!("parquet source worker failed: {err}")))?
        }
    }
}

/// Streams records from any configured source in bounded batches of at most
/// `batch_size` records so large corpora never have to fit in memory at once.
/// When `skip_unchanged_sources` is true and `checkpoint` is provided, files
/// or S3 objects whose metadata/content hash match a completed entry in the
/// checkpoint are skipped without reading or downloading.
#[allow(clippy::too_many_arguments)]
pub async fn stream_source(
    config: &PipelineConfig,
    base_dir: &Path,
    env: &SourceEnvironment,
    batch_size: usize,
    checkpoint: Option<IngestionCheckpoint>,
    skip_unchanged_sources: bool,
    approve_network: bool,
    cancel: &CancellationToken,
) -> Result<SourceStreamInit, IngestionError> {
    let batch_size = batch_size.max(1);
    let snapshot_time = Utc::now();
    // Bounded channel (capacity 4) applies backpressure so the producer cannot
    // race ahead and accumulate unbounded batches in memory.
    let (tx, rx) = tokio::sync::mpsc::channel(4);

    match &config.source {
        SourceConfig::Relational {
            connection,
            query,
            max_records,
        } => {
            check_secret_columns(&config.mapping)?;
            let queries = env.queries.clone().ok_or_else(|| {
                IngestionError::InvalidConfig("relational sources need a query executor".into())
            })?;
            let profile = read_only_profile(connection, base_dir, env.saved_profile.as_ref())?;
            let identity = connection.identity(base_dir);
            let read_only = Some(read_only_evidence(profile.database_type));
            let query = query.clone();
            let max_records = *max_records;
            let mapping = config.mapping.clone();
            let cancel = cancel.clone();
            let source_key = identity.clone();
            tokio::spawn(async move {
                let res = stream_relational(
                    queries.as_ref(),
                    &profile,
                    &query,
                    &source_key,
                    &mapping,
                    max_records,
                    batch_size,
                    &cancel,
                    &tx,
                )
                .await;
                if let Err(err) = res {
                    let _ = tx.send(Err(err)).await;
                }
            });
            Ok(SourceStreamInit {
                kind: "relational".into(),
                identity,
                snapshot_time,
                read_only,
                rx,
            })
        }
        SourceConfig::File {
            root,
            path,
            format,
            max_records,
        } => {
            check_secret_columns(&config.mapping)?;
            let root = resolve(base_dir, root);
            let full_path = root.join(path);
            let identity = full_path.display().to_string();
            let path = path.clone();
            let format = *format;
            let max_records = *max_records;
            let mapping = config.mapping.clone();
            let cancel = cancel.clone();
            tokio::task::spawn_blocking(move || {
                let res = if format == FileFormat::Parquet && full_path.is_dir() {
                    stream_local_parquet_path(
                        &full_path,
                        batch_size,
                        max_records,
                        &mapping,
                        checkpoint.as_ref(),
                        skip_unchanged_sources,
                        &cancel,
                        &tx,
                    )
                } else {
                    stream_single_file(
                        &root,
                        &path,
                        format,
                        batch_size,
                        max_records,
                        &mapping,
                        checkpoint.as_ref(),
                        skip_unchanged_sources,
                        &cancel,
                        &tx,
                    )
                };
                if let Err(err) = res {
                    let _ = tx.blocking_send(Err(err));
                }
            });
            Ok(SourceStreamInit {
                kind: "file".into(),
                identity,
                snapshot_time,
                read_only: None,
                rx,
            })
        }
        SourceConfig::Documents {
            root,
            extensions,
            max_records,
        } => {
            let root = resolve(base_dir, root);
            let identity = root.display().to_string();
            let extensions = extensions.clone();
            let max_records = *max_records;
            let cancel = cancel.clone();
            tokio::task::spawn_blocking(move || {
                let res = stream_documents(
                    &root,
                    &extensions,
                    max_records,
                    checkpoint.as_ref(),
                    skip_unchanged_sources,
                    &cancel,
                    &tx,
                );
                if let Err(err) = res {
                    let _ = tx.blocking_send(Err(err));
                }
            });
            Ok(SourceStreamInit {
                kind: "documents".into(),
                identity,
                snapshot_time,
                read_only: None,
                rx,
            })
        }
        SourceConfig::Parquet {
            uri,
            batch_size: parquet_batch_size,
            max_records,
        } => {
            check_secret_columns(&config.mapping)?;
            let effective_batch = (*parquet_batch_size).min(batch_size).max(1);
            if S3ParquetUri::is_s3_uri(uri) {
                let parsed = S3ParquetUri::parse(uri)?;
                if !approve_network {
                    return Err(IngestionError::ApprovalRequired(
                        "reading s3:// Parquet sources requires network approval".into(),
                    ));
                }
                let identity = parsed.canonical_uri();
                let max_records = *max_records;
                let mapping = config.mapping.clone();
                let cancel = cancel.clone();
                tokio::spawn(async move {
                    let res = stream_s3_parquet(
                        parsed,
                        effective_batch,
                        max_records,
                        &mapping,
                        checkpoint.as_ref(),
                        skip_unchanged_sources,
                        &cancel,
                        &tx,
                    )
                    .await;
                    if let Err(err) = res {
                        let _ = tx.send(Err(err)).await;
                    }
                });
                Ok(SourceStreamInit {
                    kind: "parquet".into(),
                    identity,
                    snapshot_time,
                    read_only: None,
                    rx,
                })
            } else {
                let target = resolve(base_dir, Path::new(uri));
                let identity = target.display().to_string();
                let max_records = *max_records;
                let mapping = config.mapping.clone();
                let cancel = cancel.clone();
                tokio::task::spawn_blocking(move || {
                    let res = stream_local_parquet_path(
                        &target,
                        effective_batch,
                        max_records,
                        &mapping,
                        checkpoint.as_ref(),
                        skip_unchanged_sources,
                        &cancel,
                        &tx,
                    );
                    if let Err(err) = res {
                        let _ = tx.blocking_send(Err(err));
                    }
                });
                Ok(SourceStreamInit {
                    kind: "parquet".into(),
                    identity,
                    snapshot_time,
                    read_only: None,
                    rx,
                })
            }
        }
    }
}

fn finish(
    builder: RecordBuilder<'_>,
    kind: &str,
    identity: String,
    snapshot_time: DateTime<Utc>,
    columns: Vec<ColumnClassification>,
    read_only: Option<ReadOnlyEvidence>,
) -> SourceSnapshot {
    SourceSnapshot {
        kind: kind.to_owned(),
        identity,
        snapshot_time,
        records: builder.records,
        columns,
        truncated: builder.truncated,
        rejected_count: builder.rejected_count,
        rejected: builder.rejected,
        read_only,
    }
}

async fn read_relational(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    query: &str,
    builder: &mut RecordBuilder<'_>,
    cancel: &CancellationToken,
) -> Result<Vec<String>, IngestionError> {
    let mut handle = queries
        .execute_full_values(profile, None, query, 256)
        .await
        .map_err(|error| IngestionError::Source(error.to_string()))?;
    let mut columns: Vec<String> = Vec::new();
    let mut indices: Option<MappedColumnIndices> = None;
    let mut stopped = false;
    while let Some(event) = handle.events.recv().await {
        if cancel.is_cancelled() && !stopped {
            let _ = queries.cancel(&handle.task_id).await;
            return Err(IngestionError::Cancelled);
        }
        match event {
            QueryEvent::ResultSet {
                index: 0,
                columns: set,
            } => {
                columns = set.into_iter().map(|column| column.name).collect();
                indices = Some(MappedColumnIndices::from_names(&columns, builder.mapping));
            }
            QueryEvent::Rows { index: 0, rows } if !stopped => {
                let idx = indices.get_or_insert_with(|| {
                    MappedColumnIndices::from_names(&columns, builder.mapping)
                });
                for row in rows {
                    if !builder.push_cells(&row, idx) {
                        stopped = true;
                        let _ = queries.cancel(&handle.task_id).await;
                        break;
                    }
                }
            }
            QueryEvent::TruncatedCells { .. } | QueryEvent::SpillManifest { .. } => {
                return Err(IngestionError::Source(
                    "the query service cut or spilled values; ingestion needs full values".into(),
                ));
            }
            QueryEvent::Error { message } => return Err(IngestionError::Source(message)),
            QueryEvent::Completed { .. } => break,
            QueryEvent::Cancelled => {
                if stopped {
                    break;
                }
                return Err(IngestionError::Cancelled);
            }
            _ => {}
        }
    }
    let missing: Vec<&str> = mapped_columns(builder.mapping)
        .into_iter()
        .filter(|name| !columns.iter().any(|column| column == name))
        .collect();
    if !missing.is_empty() && !columns.is_empty() {
        return Err(IngestionError::Source(format!(
            "query result is missing mapped columns: {}",
            missing.join(", ")
        )));
    }
    Ok(columns)
}

fn read_file(
    root: &Path,
    path: &Path,
    format: FileFormat,
    builder: &mut RecordBuilder<'_>,
    cancel: &CancellationToken,
) -> Result<Vec<String>, IngestionError> {
    let format = match format {
        FileFormat::Csv => TransferFormat::Csv,
        FileFormat::JsonLines => TransferFormat::JsonLines,
        FileFormat::Parquet => TransferFormat::Parquet,
    };
    let inspection = inspect_import(
        root,
        path,
        format,
        ImportInspectionOptions::default(),
        cancel,
        |_| {},
    )?;
    let schema = inspection.suggested_schema.clone();
    let columns: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
    let mapping = inspection.identity_mapping();
    let reviewed = inspection.review(ImportReview {
        table: "ingestion_source".into(),
        schema,
        mapping,
        rejection_policy: RejectionPolicy::QuarantineRows,
    })?;
    let options = ImportOptions {
        max_rows: (builder.max_records as u64 + 1).min(sqlly_lance::MAX_TRANSFER_ROWS),
        ..ImportOptions::default()
    };
    let (report, intent) = plan_import(&reviewed, options, cancel, |_| {})?.into_parts();
    for rejection in &report.rejections {
        builder.reject(None, rejection.message.clone());
    }
    let Some(MutationIntent::Append { batches, .. }) = intent else {
        if report.accepted_rows == 0 {
            return Ok(columns);
        }
        return Err(IngestionError::Source(format!(
            "file import is not ready: {:?} {}",
            report.status,
            report.failure.unwrap_or_default()
        )));
    };
    'batches: for batch in batches {
        let indices = MappedColumnIndices::from_schema(batch.schema().as_ref(), builder.mapping);
        for row in 0..batch.num_rows() {
            if !builder.push_arrow_row(&batch, row, &indices)? {
                break 'batches;
            }
        }
    }
    Ok(columns)
}

fn read_documents(
    root: &Path,
    extensions: &[String],
    builder: &mut RecordBuilder<'_>,
    cancel: &CancellationToken,
) -> Result<(), IngestionError> {
    let root = root
        .canonicalize()
        .map_err(|error| IngestionError::Source(format!("{}: {error}", root.display())))?;
    let mut files = Vec::new();
    collect_files(
        &root,
        extensions,
        &mut files,
        builder.max_records + 1,
        cancel,
    )?;
    files.sort();
    for path in files {
        if cancel.is_cancelled() {
            return Err(IngestionError::Cancelled);
        }
        let relative = path
            .strip_prefix(&root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let metadata =
            std::fs::metadata(&path).map_err(|error| IngestionError::Source(error.to_string()))?;
        let mut row = BTreeMap::new();
        row.insert("path".to_owned(), Value::String(relative.clone()));
        row.insert(
            "extension".to_owned(),
            Value::String(
                path.extension()
                    .map(|e| e.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default(),
            ),
        );
        row.insert("bytes".to_owned(), Value::from(metadata.len()));
        if let Ok(modified) = metadata.modified() {
            row.insert(
                "modified".to_owned(),
                Value::String(DateTime::<Utc>::from(modified).to_rfc3339()),
            );
        }
        if metadata.len() > MAX_DOCUMENT_BYTES {
            builder.position += 1;
            builder.reject(Some(relative), "document exceeds the 8 MiB limit");
            continue;
        }
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if ext == "pdf" {
            match extract_pdf_text(&path) {
                Ok(text) => {
                    row.insert("text".to_owned(), Value::String(text));
                    if !builder.push(&row) {
                        break;
                    }
                }
                Err(reason) => {
                    builder.position += 1;
                    builder.reject(Some(relative), &reason);
                }
            }
            continue;
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                row.insert("text".to_owned(), Value::String(text));
                if !builder.push(&row) {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                builder.position += 1;
                builder.reject(Some(relative), "document is not valid UTF-8 text");
            }
            Err(error) => {
                return Err(IngestionError::Source(format!(
                    "{}: {error}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

fn extract_pdf_text(path: &Path) -> Result<String, String> {
    let doc = lopdf::Document::load(path).map_err(|e| format!("failed to parse PDF: {e}"))?;
    let mut page_numbers: Vec<u32> = doc.get_pages().keys().copied().collect();
    page_numbers.sort_unstable();
    if page_numbers.is_empty() {
        return Err("PDF has no pages".to_string());
    }
    let text = doc
        .extract_text(&page_numbers)
        .map_err(|e| format!("failed to extract PDF text: {e}"))?;
    if text.trim().is_empty() {
        return Err("PDF contains no extractable text (scanned image?)".to_string());
    }
    Ok(text)
}

fn collect_files(
    dir: &Path,
    extensions: &[String],
    out: &mut Vec<PathBuf>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<(), IngestionError> {
    if cancel.is_cancelled() {
        return Err(IngestionError::Cancelled);
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .map_err(|error| IngestionError::Source(format!("{}: {error}", dir.display())))?
        .filter_map(Result::ok)
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if cancel.is_cancelled() {
            return Err(IngestionError::Cancelled);
        }
        if out.len() >= limit {
            return Ok(());
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "_sqlly_ingestion" {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|error| IngestionError::Source(error.to_string()))?;
        let path = entry.path();
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_files(&path, extensions, out, limit, cancel)?;
        } else if path.extension().is_some_and(|ext| {
            extensions
                .iter()
                .any(|wanted| ext.to_string_lossy().eq_ignore_ascii_case(wanted))
        }) {
            out.push(path);
        }
    }
    Ok(())
}

fn file_mtime_unix_secs(meta: &std::fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
}

fn file_sha256_hex(path: &Path) -> Result<String, IngestionError> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)
        .map_err(|error| IngestionError::Source(format!("{}: {error}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|error| IngestionError::Source(format!("{}: {error}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(crate::lance_util::encode_hex_lower(&hasher.finalize()))
}

fn collect_parquet_files(
    target: &Path,
    cancel: &CancellationToken,
) -> Result<(PathBuf, Vec<PathBuf>), IngestionError> {
    if cancel.is_cancelled() {
        return Err(IngestionError::Cancelled);
    }
    let canonical = target
        .canonicalize()
        .map_err(|error| IngestionError::Source(format!("{}: {error}", target.display())))?;
    if canonical.is_file() {
        let root = canonical
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        return Ok((root, vec![canonical]));
    }
    if canonical.is_dir() {
        let mut files = Vec::new();
        let exts = vec!["parquet".to_owned()];
        collect_files(&canonical, &exts, &mut files, usize::MAX, cancel)?;
        files.sort();
        return Ok((canonical, files));
    }
    Err(IngestionError::Source(format!(
        "parquet source {} is neither a file nor a directory",
        target.display()
    )))
}

type ParquetFileBatches = (
    Vec<String>,
    Vec<RecordBatch>,
    Vec<sqlly_lance::ImportRejection>,
);

fn read_parquet_file_batches(
    root: &Path,
    rel_path: &Path,
    batch_rows: usize,
    max_rows: u64,
    cancel: &CancellationToken,
) -> Result<ParquetFileBatches, IngestionError> {
    let batch_rows = batch_rows.clamp(1, sqlly_lance::MAX_TRANSFER_BATCH_ROWS);
    let inspection = inspect_import(
        root,
        rel_path,
        TransferFormat::Parquet,
        ImportInspectionOptions {
            batch_rows,
            ..ImportInspectionOptions::default()
        },
        cancel,
        |_| {},
    )?;
    let schema = inspection.suggested_schema.clone();
    let columns: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
    let mapping = inspection.identity_mapping();
    let reviewed = inspection.review(ImportReview {
        table: "ingestion_source".into(),
        schema,
        mapping,
        rejection_policy: RejectionPolicy::QuarantineRows,
    })?;
    let options = ImportOptions {
        max_rows: max_rows.min(sqlly_lance::MAX_TRANSFER_ROWS),
        batch_rows,
        ..ImportOptions::default()
    };
    let (report, intent) = plan_import(&reviewed, options, cancel, |_| {})?.into_parts();
    let Some(MutationIntent::Append { batches, .. }) = intent else {
        if report.accepted_rows == 0 {
            return Ok((columns, Vec::new(), report.rejections));
        }
        return Err(IngestionError::Source(format!(
            "parquet import is not ready: {:?} {}",
            report.status,
            report.failure.unwrap_or_default()
        )));
    };
    Ok((columns, batches, report.rejections))
}

fn read_local_parquet_path(
    target: &Path,
    batch_size: usize,
    builder: &mut RecordBuilder<'_>,
    cancel: &CancellationToken,
) -> Result<Vec<String>, IngestionError> {
    let (root, files) = collect_parquet_files(target, cancel)?;
    let mut columns = Vec::new();
    for file in files {
        if cancel.is_cancelled() {
            return Err(IngestionError::Cancelled);
        }
        let rel = file
            .strip_prefix(&root)
            .map(Path::to_path_buf)
            .unwrap_or_else(|_| file.clone());
        let remaining = (builder.max_records.saturating_sub(builder.accepted_count)) as u64 + 1;
        let (file_cols, batches, rejections) =
            read_parquet_file_batches(&root, &rel, batch_size, remaining, cancel)?;
        if columns.is_empty() {
            columns = file_cols;
        }
        for rejection in rejections {
            builder.reject(None, rejection.message);
        }
        for batch in batches {
            let indices =
                MappedColumnIndices::from_schema(batch.schema().as_ref(), builder.mapping);
            for row in 0..batch.num_rows() {
                if !builder.push_arrow_row(&batch, row, &indices)? {
                    return Ok(columns);
                }
            }
        }
    }
    Ok(columns)
}

#[allow(clippy::too_many_arguments)]
fn stream_local_parquet_path(
    target: &Path,
    batch_size: usize,
    max_records: usize,
    mapping: &FieldMapping,
    checkpoint: Option<&IngestionCheckpoint>,
    skip_unchanged_sources: bool,
    cancel: &CancellationToken,
    tx: &tokio::sync::mpsc::Sender<Result<SourceStreamEvent, IngestionError>>,
) -> Result<(), IngestionError> {
    let (root, files) = collect_parquet_files(target, cancel)?;
    let mut builder = RecordBuilder::new(mapping, max_records);
    let mut announced_columns = false;

    for file in files {
        if cancel.is_cancelled() {
            return Err(IngestionError::Cancelled);
        }
        let rel = file
            .strip_prefix(&root)
            .map(Path::to_path_buf)
            .unwrap_or_else(|_| file.clone());
        let source_key = rel.to_string_lossy().replace('\\', "/");
        let meta = std::fs::metadata(&file)
            .map_err(|error| IngestionError::Source(format!("{}: {error}", file.display())))?;
        let mtime = file_mtime_unix_secs(&meta);
        let size = Some(meta.len());

        if skip_unchanged_sources
            && let Some(ckpt) = checkpoint
            && ckpt.is_source_unchanged(&source_key, mtime, size, None)
        {
            let prev_rows = ckpt.source_row_offset(&source_key);
            if tx
                .blocking_send(Ok(SourceStreamEvent::SkippedUnchanged {
                    source_key,
                    previous_rows: prev_rows,
                }))
                .is_err()
            {
                return Ok(());
            }
            continue;
        }

        let content_hash = file_sha256_hex(&file)?;
        if skip_unchanged_sources
            && let Some(ckpt) = checkpoint
            && ckpt.is_source_unchanged(&source_key, mtime, size, Some(&content_hash))
        {
            let prev_rows = ckpt.source_row_offset(&source_key);
            if tx
                .blocking_send(Ok(SourceStreamEvent::SkippedUnchanged {
                    source_key,
                    previous_rows: prev_rows,
                }))
                .is_err()
            {
                return Ok(());
            }
            continue;
        }

        let source_meta = SourceFileMeta {
            source_key: source_key.clone(),
            mtime_unix_secs: mtime,
            size_bytes: size,
            content_hash: Some(content_hash),
        };
        let remaining = (max_records.saturating_sub(builder.accepted_count)) as u64 + 1;
        let (file_cols, batches, rejections) =
            read_parquet_file_batches(&root, &rel, batch_size, remaining, cancel)?;
        if !announced_columns && !file_cols.is_empty() {
            announced_columns = true;
            if tx
                .blocking_send(Ok(SourceStreamEvent::Columns(classify_columns(
                    &file_cols, mapping,
                ))))
                .is_err()
            {
                return Ok(());
            }
        }
        for rejection in rejections {
            builder.reject(None, rejection.message);
        }

        let mut source_row_offset = 0u64;
        let mut hit_limit = false;
        for batch in batches {
            if cancel.is_cancelled() {
                return Err(IngestionError::Cancelled);
            }
            let indices =
                MappedColumnIndices::from_schema(batch.schema().as_ref(), builder.mapping);
            for row in 0..batch.num_rows() {
                if !builder.push_arrow_row(&batch, row, &indices)? {
                    hit_limit = true;
                    break;
                }
                if builder.records.len() >= batch_size {
                    let (records, rejected, rejected_count) = builder.drain_records();
                    source_row_offset += records.len() as u64;
                    if tx
                        .blocking_send(Ok(SourceStreamEvent::Batch(SourceBatch {
                            source_key: source_key.clone(),
                            source_meta: source_meta.clone(),
                            records,
                            row_offset: source_row_offset,
                            is_final_for_source: false,
                            rejected_count,
                            rejected,
                            truncated: builder.truncated,
                        })))
                        .is_err()
                    {
                        return Ok(());
                    }
                }
            }
            if hit_limit {
                break;
            }
        }

        let (records, rejected, rejected_count) = builder.drain_records();
        source_row_offset += records.len() as u64;
        if tx
            .blocking_send(Ok(SourceStreamEvent::Batch(SourceBatch {
                source_key,
                source_meta,
                records,
                row_offset: source_row_offset,
                is_final_for_source: !hit_limit,
                rejected_count,
                rejected,
                truncated: builder.truncated,
            })))
            .is_err()
        {
            return Ok(());
        }
        if hit_limit {
            break;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn stream_s3_parquet(
    s3_uri: S3ParquetUri,
    batch_size: usize,
    max_records: usize,
    mapping: &FieldMapping,
    checkpoint: Option<&IngestionCheckpoint>,
    skip_unchanged_sources: bool,
    cancel: &CancellationToken,
    tx: &tokio::sync::mpsc::Sender<Result<SourceStreamEvent, IngestionError>>,
) -> Result<(), IngestionError> {
    let canonical = s3_uri.canonical_uri();
    let (store, base_path) = lance::io::ObjectStore::from_uri(&canonical)
        .await
        .map_err(|error| IngestionError::Source(format!("S3 open {canonical}: {error}")))?;

    let mut objects = Vec::new();
    if s3_uri.prefix.to_ascii_lowercase().ends_with(".parquet") {
        let size = store
            .size(&base_path)
            .await
            .map_err(|error| IngestionError::Source(format!("S3 stat {canonical}: {error}")))?;
        objects.push((base_path.to_string(), base_path.clone(), size, None, None));
    } else {
        let mut list_stream = store.list(Some(base_path));
        while let Some(item) = list_stream.next().await {
            if cancel.is_cancelled() {
                return Err(IngestionError::Cancelled);
            }
            let meta = item
                .map_err(|error| IngestionError::Source(format!("S3 list {canonical}: {error}")))?;
            let key = meta.location.to_string();
            if key.to_ascii_lowercase().ends_with(".parquet") {
                objects.push((
                    key,
                    meta.location,
                    meta.size,
                    Some(meta.last_modified.timestamp()),
                    meta.e_tag,
                ));
            }
        }
        objects.sort_by(|a, b| a.0.cmp(&b.0));
    }

    let mut remaining_records = max_records;
    let mut announced_columns = false;

    for (source_key, location, size_bytes, mtime_unix_secs, e_tag) in objects {
        if cancel.is_cancelled() {
            return Err(IngestionError::Cancelled);
        }
        if remaining_records == 0 {
            break;
        }
        if skip_unchanged_sources
            && let Some(ckpt) = checkpoint
            && ckpt.is_source_unchanged(
                &source_key,
                mtime_unix_secs,
                Some(size_bytes),
                e_tag.as_deref(),
            )
        {
            let prev_rows = ckpt.source_row_offset(&source_key);
            if tx
                .send(Ok(SourceStreamEvent::SkippedUnchanged {
                    source_key,
                    previous_rows: prev_rows,
                }))
                .await
                .is_err()
            {
                return Ok(());
            }
            continue;
        }

        // Stream one S3 object at a time to a bounded tempfile on disk so we
        // never hold multiple Parquet objects in memory simultaneously.
        let reader = store
            .open(&location)
            .await
            .map_err(|error| IngestionError::Source(format!("S3 get {source_key}: {error}")))?;
        let mut byte_stream = reader
            .get_stream()
            .await
            .map_err(|error| IngestionError::Source(format!("S3 stream {source_key}: {error}")))?;
        let temp_dir = tempfile::tempdir()
            .map_err(|error| IngestionError::Source(format!("tempdir for S3 parquet: {error}")))?;
        let local_file = temp_dir.path().join("object.parquet");
        let mut out_file = tokio::fs::File::create(&local_file)
            .await
            .map_err(|error| IngestionError::Source(format!("create temp parquet: {error}")))?;
        let mut hasher = Sha256::new();
        while let Some(chunk) = byte_stream.next().await {
            if cancel.is_cancelled() {
                return Err(IngestionError::Cancelled);
            }
            let bytes = chunk.map_err(|error| {
                IngestionError::Source(format!("S3 read {source_key}: {error}"))
            })?;
            hasher.update(&bytes);
            tokio::io::AsyncWriteExt::write_all(&mut out_file, &bytes)
                .await
                .map_err(|error| IngestionError::Source(format!("write temp parquet: {error}")))?;
        }
        tokio::io::AsyncWriteExt::flush(&mut out_file)
            .await
            .map_err(|error| IngestionError::Source(format!("flush temp parquet: {error}")))?;
        drop(out_file);

        let content_hash =
            e_tag.unwrap_or_else(|| crate::lance_util::encode_hex_lower(&hasher.finalize()));
        let source_meta = SourceFileMeta {
            source_key: source_key.clone(),
            mtime_unix_secs,
            size_bytes: Some(size_bytes),
            content_hash: Some(content_hash),
        };
        let mapping_clone = mapping.clone();
        let cancel_clone = cancel.clone();
        let temp_root = temp_dir.path().to_path_buf();
        let rel = PathBuf::from("object.parquet");
        let (file_cols, batches, rejections) = tokio::task::spawn_blocking(move || {
            read_parquet_file_batches(
                &temp_root,
                &rel,
                batch_size,
                remaining_records as u64 + 1,
                &cancel_clone,
            )
        })
        .await
        .map_err(|error| IngestionError::Source(format!("S3 parquet worker failed: {error}")))??;

        if !announced_columns && !file_cols.is_empty() {
            announced_columns = true;
            if tx
                .send(Ok(SourceStreamEvent::Columns(classify_columns(
                    &file_cols,
                    &mapping_clone,
                ))))
                .await
                .is_err()
            {
                return Ok(());
            }
        }

        let mut builder = RecordBuilder::new(&mapping_clone, remaining_records);
        for rejection in rejections {
            builder.reject(None, rejection.message);
        }
        let mut source_row_offset = 0u64;
        let mut hit_limit = false;
        for batch in batches {
            let indices =
                MappedColumnIndices::from_schema(batch.schema().as_ref(), builder.mapping);
            for row in 0..batch.num_rows() {
                if !builder.push_arrow_row(&batch, row, &indices)? {
                    hit_limit = true;
                    break;
                }
                if builder.records.len() >= batch_size {
                    let (records, rejected, rejected_count) = builder.drain_records();
                    source_row_offset += records.len() as u64;
                    remaining_records = remaining_records.saturating_sub(records.len());
                    if tx
                        .send(Ok(SourceStreamEvent::Batch(SourceBatch {
                            source_key: source_key.clone(),
                            source_meta: source_meta.clone(),
                            records,
                            row_offset: source_row_offset,
                            is_final_for_source: false,
                            rejected_count,
                            rejected,
                            truncated: builder.truncated,
                        })))
                        .await
                        .is_err()
                    {
                        return Ok(());
                    }
                }
            }
            if hit_limit {
                break;
            }
        }

        let (records, rejected, rejected_count) = builder.drain_records();
        source_row_offset += records.len() as u64;
        remaining_records = remaining_records.saturating_sub(records.len());
        if tx
            .send(Ok(SourceStreamEvent::Batch(SourceBatch {
                source_key,
                source_meta,
                records,
                row_offset: source_row_offset,
                is_final_for_source: !hit_limit,
                rejected_count,
                rejected,
                truncated: builder.truncated,
            })))
            .await
            .is_err()
        {
            return Ok(());
        }
        drop(temp_dir);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn stream_single_file(
    root: &Path,
    path: &Path,
    format: FileFormat,
    batch_size: usize,
    max_records: usize,
    mapping: &FieldMapping,
    checkpoint: Option<&IngestionCheckpoint>,
    skip_unchanged_sources: bool,
    cancel: &CancellationToken,
    tx: &tokio::sync::mpsc::Sender<Result<SourceStreamEvent, IngestionError>>,
) -> Result<(), IngestionError> {
    let full_path = root.join(path);
    let source_key = path.to_string_lossy().replace('\\', "/");
    let meta = std::fs::metadata(&full_path)
        .map_err(|error| IngestionError::Source(format!("{}: {error}", full_path.display())))?;
    let mtime = file_mtime_unix_secs(&meta);
    let size = Some(meta.len());

    if skip_unchanged_sources
        && let Some(ckpt) = checkpoint
        && ckpt.is_source_unchanged(&source_key, mtime, size, None)
    {
        let prev_rows = ckpt.source_row_offset(&source_key);
        let _ = tx.blocking_send(Ok(SourceStreamEvent::SkippedUnchanged {
            source_key,
            previous_rows: prev_rows,
        }));
        return Ok(());
    }
    let content_hash = file_sha256_hex(&full_path)?;
    if skip_unchanged_sources
        && let Some(ckpt) = checkpoint
        && ckpt.is_source_unchanged(&source_key, mtime, size, Some(&content_hash))
    {
        let prev_rows = ckpt.source_row_offset(&source_key);
        let _ = tx.blocking_send(Ok(SourceStreamEvent::SkippedUnchanged {
            source_key,
            previous_rows: prev_rows,
        }));
        return Ok(());
    }

    let source_meta = SourceFileMeta {
        source_key: source_key.clone(),
        mtime_unix_secs: mtime,
        size_bytes: size,
        content_hash: Some(content_hash),
    };
    let transfer_format = match format {
        FileFormat::Csv => TransferFormat::Csv,
        FileFormat::JsonLines => TransferFormat::JsonLines,
        FileFormat::Parquet => TransferFormat::Parquet,
    };
    let batch_rows = batch_size.clamp(1, sqlly_lance::MAX_TRANSFER_BATCH_ROWS);
    let inspection = inspect_import(
        root,
        path,
        transfer_format,
        ImportInspectionOptions {
            batch_rows,
            ..ImportInspectionOptions::default()
        },
        cancel,
        |_| {},
    )?;
    let schema = inspection.suggested_schema.clone();
    let columns: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
    if tx
        .blocking_send(Ok(SourceStreamEvent::Columns(classify_columns(
            &columns, mapping,
        ))))
        .is_err()
    {
        return Ok(());
    }
    let identity_mapping = inspection.identity_mapping();
    let reviewed = inspection.review(ImportReview {
        table: "ingestion_source".into(),
        schema,
        mapping: identity_mapping,
        rejection_policy: RejectionPolicy::QuarantineRows,
    })?;
    let options = ImportOptions {
        max_rows: (max_records as u64 + 1).min(sqlly_lance::MAX_TRANSFER_ROWS),
        batch_rows,
        ..ImportOptions::default()
    };
    let (report, intent) = plan_import(&reviewed, options, cancel, |_| {})?.into_parts();
    let mut builder = RecordBuilder::new(mapping, max_records);
    for rejection in &report.rejections {
        builder.reject(None, rejection.message.clone());
    }
    let Some(MutationIntent::Append { batches, .. }) = intent else {
        if report.accepted_rows == 0 {
            let (records, rejected, rejected_count) = builder.drain_records();
            let _ = tx.blocking_send(Ok(SourceStreamEvent::Batch(SourceBatch {
                source_key,
                source_meta,
                records,
                row_offset: 0,
                is_final_for_source: true,
                rejected_count,
                rejected,
                truncated: false,
            })));
            return Ok(());
        }
        return Err(IngestionError::Source(format!(
            "file import is not ready: {:?} {}",
            report.status,
            report.failure.unwrap_or_default()
        )));
    };
    let mut row_offset = 0u64;
    let mut hit_limit = false;
    for batch in batches {
        if cancel.is_cancelled() {
            return Err(IngestionError::Cancelled);
        }
        let indices = MappedColumnIndices::from_schema(batch.schema().as_ref(), builder.mapping);
        for row in 0..batch.num_rows() {
            if !builder.push_arrow_row(&batch, row, &indices)? {
                hit_limit = true;
                break;
            }
            if builder.records.len() >= batch_size {
                let (records, rejected, rejected_count) = builder.drain_records();
                row_offset += records.len() as u64;
                if tx
                    .blocking_send(Ok(SourceStreamEvent::Batch(SourceBatch {
                        source_key: source_key.clone(),
                        source_meta: source_meta.clone(),
                        records,
                        row_offset,
                        is_final_for_source: false,
                        rejected_count,
                        rejected,
                        truncated: builder.truncated,
                    })))
                    .is_err()
                {
                    return Ok(());
                }
            }
        }
        if hit_limit {
            break;
        }
    }
    let (records, rejected, rejected_count) = builder.drain_records();
    row_offset += records.len() as u64;
    let _ = tx.blocking_send(Ok(SourceStreamEvent::Batch(SourceBatch {
        source_key,
        source_meta,
        records,
        row_offset,
        is_final_for_source: !hit_limit,
        rejected_count,
        rejected,
        truncated: builder.truncated,
    })));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn stream_documents(
    root: &Path,
    extensions: &[String],
    max_records: usize,
    checkpoint: Option<&IngestionCheckpoint>,
    skip_unchanged_sources: bool,
    cancel: &CancellationToken,
    tx: &tokio::sync::mpsc::Sender<Result<SourceStreamEvent, IngestionError>>,
) -> Result<(), IngestionError> {
    let root = root
        .canonicalize()
        .map_err(|error| IngestionError::Source(format!("{}: {error}", root.display())))?;
    let mut files = Vec::new();
    collect_files(&root, extensions, &mut files, max_records + 1, cancel)?;
    files.sort();
    let mapping = FieldMapping {
        id_column: "path".into(),
        text_columns: vec!["text".into()],
        metadata_columns: vec!["path".into(), "extension".into(), "bytes".into()],
        timestamp_column: Some("modified".into()),
        ..FieldMapping::default()
    };
    let mut builder = RecordBuilder::new(&mapping, max_records);

    for path in files {
        if cancel.is_cancelled() {
            return Err(IngestionError::Cancelled);
        }
        let relative = path
            .strip_prefix(&root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let metadata =
            std::fs::metadata(&path).map_err(|error| IngestionError::Source(error.to_string()))?;
        let mtime = file_mtime_unix_secs(&metadata);
        let size = Some(metadata.len());

        if skip_unchanged_sources
            && let Some(ckpt) = checkpoint
            && ckpt.is_source_unchanged(&relative, mtime, size, None)
        {
            let prev_rows = ckpt.source_row_offset(&relative).max(1);
            if tx
                .blocking_send(Ok(SourceStreamEvent::SkippedUnchanged {
                    source_key: relative,
                    previous_rows: prev_rows,
                }))
                .is_err()
            {
                return Ok(());
            }
            continue;
        }

        let mut row = BTreeMap::new();
        row.insert("path".to_owned(), Value::String(relative.clone()));
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        row.insert("extension".to_owned(), Value::String(ext.clone()));
        row.insert("bytes".to_owned(), Value::from(metadata.len()));
        if let Ok(modified) = metadata.modified() {
            row.insert(
                "modified".to_owned(),
                Value::String(DateTime::<Utc>::from(modified).to_rfc3339()),
            );
        }
        if metadata.len() > MAX_DOCUMENT_BYTES {
            builder.position += 1;
            builder.reject(Some(relative.clone()), "document exceeds the 8 MiB limit");
            let (records, rejected, rejected_count) = builder.drain_records();
            let _ = tx.blocking_send(Ok(SourceStreamEvent::Batch(SourceBatch {
                source_key: relative.clone(),
                source_meta: SourceFileMeta {
                    source_key: relative,
                    mtime_unix_secs: mtime,
                    size_bytes: size,
                    content_hash: None,
                },
                records,
                row_offset: 0,
                is_final_for_source: true,
                rejected_count,
                rejected,
                truncated: builder.truncated,
            })));
            continue;
        }

        let text_result = if ext == "pdf" {
            extract_pdf_text(&path).map_err(Some)
        } else {
            match std::fs::read_to_string(&path) {
                Ok(text) => Ok(text),
                Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                    Err(Some("document is not valid UTF-8 text".to_owned()))
                }
                Err(error) => {
                    return Err(IngestionError::Source(format!(
                        "{}: {error}",
                        path.display()
                    )));
                }
            }
        };

        let mut hit_limit = false;
        let file_hash = match text_result {
            Ok(text) => {
                let hash = sha256_hex(text.as_bytes());
                if skip_unchanged_sources
                    && let Some(ckpt) = checkpoint
                    && ckpt.is_source_unchanged(&relative, mtime, size, Some(&hash))
                {
                    let prev_rows = ckpt.source_row_offset(&relative).max(1);
                    if tx
                        .blocking_send(Ok(SourceStreamEvent::SkippedUnchanged {
                            source_key: relative,
                            previous_rows: prev_rows,
                        }))
                        .is_err()
                    {
                        return Ok(());
                    }
                    continue;
                }
                row.insert("text".to_owned(), Value::String(text));
                if !builder.push(&row) {
                    hit_limit = true;
                }
                Some(hash)
            }
            Err(Some(reason)) => {
                builder.position += 1;
                builder.reject(Some(relative.clone()), reason);
                None
            }
            Err(None) => None,
        };

        let (records, rejected, rejected_count) = builder.drain_records();
        let row_offset = records.len() as u64;
        if tx
            .blocking_send(Ok(SourceStreamEvent::Batch(SourceBatch {
                source_key: relative.clone(),
                source_meta: SourceFileMeta {
                    source_key: relative,
                    mtime_unix_secs: mtime,
                    size_bytes: size,
                    content_hash: file_hash,
                },
                records,
                row_offset,
                is_final_for_source: !hit_limit,
                rejected_count,
                rejected,
                truncated: builder.truncated,
            })))
            .is_err()
        {
            return Ok(());
        }
        if hit_limit {
            break;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn stream_relational(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    query: &str,
    source_key: &str,
    mapping: &FieldMapping,
    max_records: usize,
    batch_size: usize,
    cancel: &CancellationToken,
    tx: &tokio::sync::mpsc::Sender<Result<SourceStreamEvent, IngestionError>>,
) -> Result<(), IngestionError> {
    let mut handle = queries
        .execute_full_values(profile, None, query, 256)
        .await
        .map_err(|error| IngestionError::Source(error.to_string()))?;
    let mut builder = RecordBuilder::new(mapping, max_records);
    let mut columns: Vec<String> = Vec::new();
    let mut indices: Option<MappedColumnIndices> = None;
    let mut stopped = false;
    let mut row_offset = 0u64;
    let source_meta = SourceFileMeta {
        source_key: source_key.to_owned(),
        mtime_unix_secs: None,
        size_bytes: None,
        content_hash: None,
    };

    while let Some(event) = handle.events.recv().await {
        if cancel.is_cancelled() && !stopped {
            let _ = queries.cancel(&handle.task_id).await;
            return Err(IngestionError::Cancelled);
        }
        match event {
            QueryEvent::ResultSet {
                index: 0,
                columns: set,
            } => {
                columns = set.into_iter().map(|column| column.name).collect();
                indices = Some(MappedColumnIndices::from_names(&columns, builder.mapping));
                if tx
                    .send(Ok(SourceStreamEvent::Columns(classify_columns(
                        &columns, mapping,
                    ))))
                    .await
                    .is_err()
                {
                    let _ = queries.cancel(&handle.task_id).await;
                    return Ok(());
                }
            }
            QueryEvent::Rows { index: 0, rows } if !stopped => {
                let idx = indices.get_or_insert_with(|| {
                    MappedColumnIndices::from_names(&columns, builder.mapping)
                });
                for row in rows {
                    if !builder.push_cells(&row, idx) {
                        stopped = true;
                        let _ = queries.cancel(&handle.task_id).await;
                        break;
                    }
                    if builder.records.len() >= batch_size {
                        let (records, rejected, rejected_count) = builder.drain_records();
                        row_offset += records.len() as u64;
                        if tx
                            .send(Ok(SourceStreamEvent::Batch(SourceBatch {
                                source_key: source_key.to_owned(),
                                source_meta: source_meta.clone(),
                                records,
                                row_offset,
                                is_final_for_source: false,
                                rejected_count,
                                rejected,
                                truncated: builder.truncated,
                            })))
                            .await
                            .is_err()
                        {
                            let _ = queries.cancel(&handle.task_id).await;
                            return Ok(());
                        }
                    }
                }
            }
            QueryEvent::TruncatedCells { .. } | QueryEvent::SpillManifest { .. } => {
                return Err(IngestionError::Source(
                    "the query service cut or spilled values; ingestion needs full values".into(),
                ));
            }
            QueryEvent::Error { message } => return Err(IngestionError::Source(message)),
            QueryEvent::Completed { .. } => break,
            QueryEvent::Cancelled => {
                if stopped {
                    break;
                }
                return Err(IngestionError::Cancelled);
            }
            _ => {}
        }
    }
    let missing: Vec<&str> = mapped_columns(builder.mapping)
        .into_iter()
        .filter(|name| !columns.iter().any(|column| column == name))
        .collect();
    if !missing.is_empty() && !columns.is_empty() {
        return Err(IngestionError::Source(format!(
            "query result is missing mapped columns: {}",
            missing.join(", ")
        )));
    }
    let (records, rejected, rejected_count) = builder.drain_records();
    row_offset += records.len() as u64;
    let _ = tx
        .send(Ok(SourceStreamEvent::Batch(SourceBatch {
            source_key: source_key.to_owned(),
            source_meta,
            records,
            row_offset,
            is_final_for_source: !stopped,
            rejected_count,
            rejected,
            truncated: builder.truncated,
        })))
        .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_without_transactions_claims_no_rollback() {
        for engine in DatabaseType::ALL {
            if engine.is_document_store() {
                assert!(matches!(
                    read_only_evidence(engine).database_mode,
                    DatabaseReadOnlyMode::ParserGateOnly
                ));
            }
        }
    }

    #[test]
    fn secret_heuristics_flag_obvious_columns_only() {
        for name in [
            "password_hash",
            "api_token",
            "apiKey",
            "AWS_SECRET_ACCESS_KEY",
            "ssn",
            "credit_card",
            "key",
            "pin",
        ] {
            assert!(is_secret_like(name), "{name}");
        }
        for name in [
            "ticket_id",
            "subject",
            "monkey",
            "sort_key",
            "keyboard",
            "region",
            "pinned",
            "classname",
        ] {
            assert!(!is_secret_like(name), "{name}");
        }
    }

    #[test]
    fn unapproved_secret_mapping_is_refused() {
        let mut mapping = FieldMapping {
            id_column: "id".into(),
            text_columns: vec!["body".into()],
            metadata_columns: vec!["api_token".into()],
            ..FieldMapping::default()
        };
        assert!(matches!(
            check_secret_columns(&mapping),
            Err(IngestionError::SecretColumnNotApproved(name)) if name == "api_token"
        ));
        mapping.approved_secret_columns.push("api_token".into());
        assert!(check_secret_columns(&mapping).is_ok());
    }

    #[test]
    fn builder_redacts_rejects_and_hashes() {
        let mapping = FieldMapping {
            id_column: "id".into(),
            text_columns: vec!["subject".into(), "notes".into()],
            metadata_columns: vec!["region".into(), "notes".into()],
            redact_columns: vec!["notes".into()],
            ..FieldMapping::default()
        };
        let mut builder = RecordBuilder::new(&mapping, 2);
        let row = |id: Value, subject: &str| {
            BTreeMap::from([
                ("id".to_owned(), id),
                ("subject".to_owned(), Value::String(subject.to_owned())),
                ("notes".to_owned(), Value::String("private".to_owned())),
                ("region".to_owned(), Value::String("eu".to_owned())),
            ])
        };
        assert!(builder.push(&row(Value::from(1), "Printer jams")));
        assert!(builder.push(&row(Value::from(1), "dup")));
        assert!(builder.push(&row(Value::Null, "no id")));
        assert!(builder.push(&row(Value::from(2), "Login fails")));
        assert!(!builder.push(&row(Value::from(3), "over limit")));
        assert!(builder.truncated);
        assert_eq!(builder.rejected_count, 2);
        let first = &builder.records[0];
        assert_eq!(first.source_id, "1");
        assert!(!first.text.contains("private"));
        assert!(first.text.contains(REDACTED));
        assert_eq!(first.metadata["notes"], Value::String(REDACTED.into()));
        assert_ne!(first.content_hash, builder.records[1].content_hash);
    }

    #[test]
    fn s3_parquet_uri_parsing_and_validation() {
        let parsed = S3ParquetUri::parse("s3://my-data.bucket/warehouse/2026/").unwrap();
        assert_eq!(parsed.bucket, "my-data.bucket");
        assert_eq!(parsed.prefix, "warehouse/2026/");
        assert_eq!(
            parsed.canonical_uri(),
            "s3://my-data.bucket/warehouse/2026/"
        );

        let root_only = S3ParquetUri::parse("s3://my-bucket").unwrap();
        assert_eq!(root_only.bucket, "my-bucket");
        assert_eq!(root_only.prefix, "");
        assert_eq!(root_only.canonical_uri(), "s3://my-bucket");

        let single_file = S3ParquetUri::parse("s3://my-bucket/part-000.parquet").unwrap();
        assert_eq!(single_file.prefix, "part-000.parquet");

        for invalid in [
            "http://bucket/path",
            "s3://",
            "s3://ab/path",
            "s3://UpperCase/path",
            "s3://-leading/path",
            "s3://trailing-/path",
            "s3://bad..dots/path",
            "s3://my-bucket/../escape.parquet",
            "s3://my-bucket/a/../../b.parquet",
            "s3://my-bucket/bad\nkey.parquet",
        ] {
            assert!(
                S3ParquetUri::parse(invalid).is_err(),
                "expected `{invalid}` to be rejected"
            );
        }
    }
}
