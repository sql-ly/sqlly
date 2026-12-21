//! The Databricks REST API as data: request paths and bodies, and the parsed
//! form of every response the driver reads. No network access.
//!
//! Field names come from the published API reference. Integers are accepted
//! as JSON numbers or strings, because the reference calls many of them
//! `int64` and JSON encoders differ on how to write those.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlly_core::ServerStatistics;

pub const STATEMENTS: &str = "/api/2.0/sql/statements";
pub const WAREHOUSES: &str = "/api/2.0/sql/warehouses";
pub const QUERY_HISTORY: &str = "/api/2.0/sql/history/queries";
pub const UNITY_CATALOG: &str = "/api/2.1/unity-catalog";

/// The largest statement the API accepts.
pub const MAX_STATEMENT_BYTES: usize = 16 * 1024 * 1024;

/// How results travel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// Arrow files behind short-lived links: any size up to 100 GiB.
    ArrowLinks,
    /// JSON inside the response: the server fails the run past 25 MiB.
    InlineJson,
}

/// Where a statement runs. The API keeps no session, so each request says it
/// again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Target {
    pub warehouse_id: String,
    pub catalog: Option<String>,
    pub schema: Option<String>,
}

/// The submit request. It never waits for the result: the sooner the reply
/// arrives, the sooner the statement has an id that can be cancelled.
pub fn submit_body(
    target: &Target,
    statement: &str,
    delivery: Delivery,
    row_limit: Option<u64>,
) -> Value {
    let (disposition, format) = match delivery {
        Delivery::ArrowLinks => ("EXTERNAL_LINKS", "ARROW_STREAM"),
        Delivery::InlineJson => ("INLINE", "JSON_ARRAY"),
    };
    let mut body = json!({
        "warehouse_id": target.warehouse_id,
        "statement": statement,
        "disposition": disposition,
        "format": format,
        "wait_timeout": "0s",
        "on_wait_timeout": "CONTINUE",
    });
    if let Some(catalog) = &target.catalog {
        body["catalog"] = json!(catalog);
    }
    if let Some(schema) = &target.schema {
        body["schema"] = json!(schema);
    }
    if let Some(limit) = row_limit {
        body["row_limit"] = json!(limit);
    }
    body
}

pub fn statement_path(id: &str) -> String {
    format!("{STATEMENTS}/{}", path_segment(id))
}

pub fn cancel_path(id: &str) -> String {
    format!("{STATEMENTS}/{}/cancel", path_segment(id))
}

pub fn chunk_path(id: &str, chunk: u64) -> String {
    format!("{STATEMENTS}/{}/result/chunks/{chunk}", path_segment(id))
}

pub fn warehouse_path(id: &str) -> String {
    format!("{WAREHOUSES}/{}", path_segment(id))
}

/// `parts` as one dotted full name in a single path segment.
pub fn full_name_segment(parts: &[&str]) -> String {
    path_segment(&parts.join("."))
}

/// Percent-encode everything but unreserved characters, so a name can never
/// add a path level or a query.
pub fn path_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A non-negative integer written as a number or a string.
pub fn uint(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
}

/// A non-empty string field.
pub fn text<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field)?.as_str().filter(|s| !s.is_empty())
}

/// A reply that is not what the API documents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Malformed(pub String);

pub fn parse_json(body: &[u8]) -> Result<Value, Malformed> {
    serde_json::from_slice(body).map_err(|e| {
        Malformed(format!(
            "the server's reply is not complete JSON ({} bytes): {e}",
            body.len()
        ))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Pending,
    Running,
    Succeeded,
    Failed,
    Canceled,
    Closed,
    /// A state this version does not know, as the server wrote it.
    Other(String),
}

impl State {
    pub fn is_finished(&self) -> bool {
        !matches!(self, State::Pending | State::Running)
    }
}

/// Why a statement failed, as the server says it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatementError {
    pub code: Option<String>,
    pub message: String,
    pub sql_state: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    /// `DECIMAL`, `LONG`, `STRUCT`, …
    pub type_name: String,
    /// The full SQL type: `DECIMAL(38,18)`, `ARRAY<INT>`.
    pub type_text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    pub format: Option<String>,
    pub columns: Vec<Column>,
    pub chunk_count: Option<u64>,
    pub row_count: Option<u64>,
    pub byte_count: Option<u64>,
    pub truncated: bool,
}

/// A presigned address of one chunk. The URL is itself a credential, so it
/// stays out of `Debug` output.
#[derive(Clone, PartialEq, Eq)]
pub struct Link {
    pub url: String,
    pub expires: Option<DateTime<Utc>>,
    pub chunk: u64,
    pub rows: Option<u64>,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Link")
            .field("chunk", &self.chunk)
            .field("rows", &self.rows)
            .field("expires", &self.expires)
            .finish_non_exhaustive()
    }
}

impl Link {
    /// Whether the link is still good for at least `margin`. One without an
    /// expiry is assumed fresh; the download then fails and is retried once.
    pub fn is_fresh(&self, now: DateTime<Utc>, margin: Duration) -> bool {
        let margin = chrono::TimeDelta::from_std(margin).unwrap_or_default();
        self.expires.is_none_or(|at| at - now > margin)
    }
}

pub type TextRow = Vec<Option<String>>;

/// One chunk of a result, or where to fetch it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Chunk {
    pub index: Option<u64>,
    pub rows: Option<Vec<TextRow>>,
    pub links: Vec<Link>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    pub id: Option<String>,
    pub state: State,
    pub error: Option<StatementError>,
    pub manifest: Manifest,
    pub chunk: Chunk,
}

/// A submit or status reply.
pub fn parse_statement(body: &[u8]) -> Result<Statement, Malformed> {
    let value = parse_json(body)?;
    let status = value
        .get("status")
        .ok_or_else(|| Malformed("the server's reply has no statement status".to_string()))?;
    let state = match text(status, "state") {
        Some("PENDING") => State::Pending,
        Some("RUNNING") => State::Running,
        Some("SUCCEEDED") => State::Succeeded,
        Some("FAILED") => State::Failed,
        Some("CANCELED") => State::Canceled,
        Some("CLOSED") => State::Closed,
        Some(other) => State::Other(other.to_string()),
        None => {
            return Err(Malformed(
                "the server's reply has no statement state".to_string(),
            ));
        }
    };
    let error = status.get("error").filter(|e| !e.is_null()).map(|error| {
        let code = text(error, "error_code").map(str::to_string);
        StatementError {
            message: text(error, "message")
                .map(str::to_string)
                .or_else(|| code.clone())
                .unwrap_or_default(),
            code,
            sql_state: text(status, "sql_state")
                .or_else(|| text(error, "sql_state"))
                .map(str::to_string),
        }
    });
    Ok(Statement {
        id: text(&value, "statement_id").map(str::to_string),
        state,
        error,
        manifest: parse_manifest(value.get("manifest").unwrap_or(&Value::Null))?,
        chunk: parse_chunk(value.get("result").unwrap_or(&Value::Null))?,
    })
}

/// A chunk reply, which is a result object on its own.
pub fn parse_chunk_reply(body: &[u8]) -> Result<Chunk, Malformed> {
    parse_chunk(&parse_json(body)?)
}

fn parse_manifest(value: &Value) -> Result<Manifest, Malformed> {
    let schema = value.get("schema").unwrap_or(&Value::Null);
    let columns: Vec<Column> = match schema.get("columns") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(columns)) => columns
            .iter()
            .map(|column| {
                let type_name = text(column, "type_name").unwrap_or_default();
                Column {
                    name: text(column, "name").unwrap_or_default().to_string(),
                    type_text: text(column, "type_text").unwrap_or(type_name).to_string(),
                    type_name: type_name.to_ascii_uppercase(),
                }
            })
            .collect(),
        Some(_) => {
            return Err(Malformed(
                "the result's column list is not a list".to_string(),
            ));
        }
    };
    if let Some(expected) = schema.get("column_count").and_then(uint)
        && expected != columns.len() as u64
    {
        return Err(Malformed(format!(
            "the result should have {expected} columns but lists {}",
            columns.len()
        )));
    }
    let count = |field: &str| value.get(field).and_then(uint);
    Ok(Manifest {
        format: text(value, "format").map(str::to_string),
        columns,
        chunk_count: count("total_chunk_count"),
        row_count: count("total_row_count"),
        byte_count: count("total_byte_count"),
        truncated: value.get("truncated").and_then(Value::as_bool) == Some(true),
    })
}

fn parse_chunk(value: &Value) -> Result<Chunk, Malformed> {
    let rows = match value.get("data_array") {
        None | Some(Value::Null) => None,
        Some(rows) => Some(parse_rows(rows)?),
    };
    let links = match value.get("external_links") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(links)) => links.iter().map(parse_link).collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(Malformed(
                "the result's link list is not a list".to_string(),
            ));
        }
    };
    Ok(Chunk {
        index: value.get("chunk_index").and_then(uint),
        rows,
        links,
    })
}

fn parse_link(value: &Value) -> Result<Link, Malformed> {
    Ok(Link {
        url: text(value, "external_link")
            .ok_or_else(|| Malformed("a result chunk has no address".to_string()))?
            .to_string(),
        expires: text(value, "expiration")
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.to_utc()),
        chunk: value.get("chunk_index").and_then(uint).unwrap_or(0),
        rows: value.get("row_count").and_then(uint),
    })
}

/// The `JSON_ARRAY` form: rows of strings and nulls.
pub fn parse_rows(value: &Value) -> Result<Vec<TextRow>, Malformed> {
    let not_rows = || Malformed("the result's rows are not a list of lists".to_string());
    value
        .as_array()
        .ok_or_else(not_rows)?
        .iter()
        .map(|row| {
            Ok(row
                .as_array()
                .ok_or_else(not_rows)?
                .iter()
                .map(|cell| match cell {
                    Value::Null => None,
                    Value::String(text) => Some(text.clone()),
                    // Documented as always a string; anything else is kept as
                    // the JSON it arrived as.
                    other => Some(other.to_string()),
                })
                .collect())
        })
        .collect()
}

/// A non-2xx reply.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApiError {
    pub status: u16,
    pub code: Option<String>,
    pub message: String,
    pub request_id: Option<String>,
    pub retry_after: Option<Duration>,
}

/// Longest piece of an unrecognised error body to show.
const MAX_RAW_ERROR_CHARS: usize = 500;

impl ApiError {
    pub fn parse(status: u16, retry_after: Option<&str>, body: &[u8]) -> Self {
        let mut error = ApiError {
            status,
            retry_after: retry_after
                .and_then(|s| s.trim().parse().ok())
                .map(Duration::from_secs),
            ..ApiError::default()
        };
        let Ok(value) = parse_json(body) else {
            // A proxy or login page. Its markup says nothing useful.
            let raw = String::from_utf8_lossy(body);
            let raw = raw.trim();
            if !raw.starts_with('<') {
                error.message = raw.chars().take(MAX_RAW_ERROR_CHARS).collect();
            }
            return error;
        };
        error.code = value.get("error_code").and_then(|code| match code {
            Value::String(code) => Some(code.clone()),
            Value::Number(code) => Some(code.to_string()),
            _ => None,
        });
        error.message = text(&value, "message")
            .or_else(|| text(&value, "error_description"))
            .or_else(|| text(&value, "error"))
            .unwrap_or_default()
            .to_string();
        for detail in value
            .get("details")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let kind = text(detail, "@type").unwrap_or_default();
            if kind.ends_with("RequestInfo") {
                error.request_id = text(detail, "request_id").map(str::to_string);
            }
            if kind.ends_with("RetryInfo") && error.retry_after.is_none() {
                error.retry_after = text(detail, "retry_delay").and_then(parse_seconds);
            }
        }
        error
    }

    /// A failure that may pass by itself. Only requests that change nothing
    /// are repeated for it.
    pub fn is_transient(&self) -> bool {
        matches!(self.status, 429 | 500 | 502 | 503 | 504)
    }

    /// Whether the server turned the request down, so nothing it asked for
    /// happened. A 5xx leaves that open.
    pub fn is_refusal(&self) -> bool {
        (300..500).contains(&self.status)
    }

    /// The text shown to the user: the server's words, then what support
    /// would ask for.
    pub fn describe(&self) -> String {
        let mut out = if self.message.is_empty() {
            "the server gave no reason".to_string()
        } else {
            self.message.clone()
        };
        let mut facts = vec![format!("HTTP {}", self.status)];
        if let Some(code) = &self.code {
            facts.insert(0, code.clone());
        }
        if let Some(id) = &self.request_id {
            facts.push(format!("request {id}"));
        }
        out.push_str(&format!(" ({})", facts.join(", ")));
        out
    }
}

/// `3.5s`, the JSON form of a protobuf duration.
fn parse_seconds(text: &str) -> Option<Duration> {
    let seconds: f64 = text.strip_suffix('s')?.parse().ok()?;
    Duration::try_from_secs_f64(seconds).ok()
}

/// Wait before repeat number `attempt` (from 0): the server's wish when it
/// gave one, capped either way so a run never looks stuck.
pub fn retry_delay(attempt: u32, wanted: Option<Duration>) -> Duration {
    const CAP: Duration = Duration::from_secs(10);
    wanted
        .unwrap_or_else(|| Duration::from_millis(500) * 2u32.saturating_pow(attempt.min(10)))
        .min(CAP)
}

/// Wait before status check number `attempt` (from 0).
pub fn poll_delay(attempt: u32) -> Duration {
    Duration::from_millis(200)
        .mul_f64(1.5f64.powi(attempt.min(10) as i32))
        .min(Duration::from_secs(2))
}

/// A position in the failing statement: 1-based line, zero-based column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub line: usize,
    pub column: usize,
}

/// The `line 2 pos 14` or `(line 2, pos 14)` in a Spark error message.
pub fn error_position(message: &str) -> Option<Position> {
    let mut rest = message;
    while let Some(at) = rest.find("line ") {
        rest = &rest[at + "line ".len()..];
        let Some((line, after)) = leading_number(rest) else {
            continue;
        };
        let after = after.trim_start_matches([',', ' ']);
        if let Some((column, _)) = after.strip_prefix("pos ").and_then(leading_number) {
            return Some(Position { line, column });
        }
    }
    None
}

fn leading_number(text: &str) -> Option<(usize, &str)> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    Some((text[..end].parse().ok()?, &text[end..]))
}

/// [`error_position`] moved from the statement sent to the script it was cut
/// from, as a 1-based line and column. `start` is the statement's byte offset.
pub fn script_position(script: &str, start: usize, at: Position) -> (usize, usize) {
    let before = script.get(..start).unwrap_or_default();
    let line = before.matches('\n').count() + at.line.max(1);
    let column = if at.line <= 1 {
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        before[line_start..].chars().count() + at.column + 1
    } else {
        at.column + 1
    };
    (line, column)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WarehouseState {
    Starting,
    Running,
    Stopping,
    Stopped,
    Deleting,
    Deleted,
    Other(String),
}

impl WarehouseState {
    pub fn code(&self) -> &str {
        match self {
            Self::Starting => "STARTING",
            Self::Running => "RUNNING",
            Self::Stopping => "STOPPING",
            Self::Stopped => "STOPPED",
            Self::Deleting => "DELETING",
            Self::Deleted => "DELETED",
            Self::Other(state) => state,
        }
    }
}

/// A SQL warehouse as the API reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warehouse {
    pub id: String,
    pub name: String,
    pub state: WarehouseState,
    pub size: Option<String>,
    pub kind: Option<String>,
    pub auto_stop_minutes: Option<u64>,
    pub clusters: Option<u64>,
    pub min_clusters: Option<u64>,
    pub max_clusters: Option<u64>,
    pub serverless: Option<bool>,
    pub photon: Option<bool>,
    pub health: Option<String>,
}

pub fn parse_warehouse(value: &Value) -> Option<Warehouse> {
    let id = text(value, "id")?.to_string();
    let count = |field: &str| value.get(field).and_then(uint);
    let flag = |field: &str| value.get(field).and_then(Value::as_bool);
    let state = match text(value, "state").unwrap_or("UNKNOWN") {
        "STARTING" => WarehouseState::Starting,
        "RUNNING" => WarehouseState::Running,
        "STOPPING" => WarehouseState::Stopping,
        "STOPPED" => WarehouseState::Stopped,
        "DELETING" => WarehouseState::Deleting,
        "DELETED" => WarehouseState::Deleted,
        other => WarehouseState::Other(other.to_string()),
    };
    let health = value.get("health").and_then(|health| {
        text(health, "summary")
            .or_else(|| text(health, "message"))
            .or_else(|| text(health, "status"))
    });
    Some(Warehouse {
        name: text(value, "name").unwrap_or(&id).to_string(),
        id,
        state,
        size: text(value, "cluster_size").map(str::to_string),
        kind: text(value, "warehouse_type").map(str::to_string),
        auto_stop_minutes: count("auto_stop_mins"),
        clusters: count("num_clusters"),
        min_clusters: count("min_num_clusters"),
        max_clusters: count("max_num_clusters"),
        serverless: flag("enable_serverless_compute"),
        photon: flag("enable_photon"),
        health: health.map(str::to_string),
    })
}

/// The query-history entries for `ids`, or `None` unless every one is there:
/// a total that silently leaves a statement out would be wrong.
pub fn history_entries(value: &Value, ids: &[String]) -> Option<Vec<Value>> {
    let entries = value.get("res")?.as_array()?;
    ids.iter()
        .map(|id| {
            entries
                .iter()
                .find(|e| text(e, "query_id") == Some(id.as_str()))
                .cloned()
        })
        .collect()
}

/// Normalized Photon, timing, and file-pruning metrics extracted from a
/// `/api/2.0/sql/history/queries` entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct DatabricksMetrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub photon_total_time_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compilation_time_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_time_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_fetch_time_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pruned_files_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_files_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_cache_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_remote_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows_produced_count: Option<u64>,
}

impl DatabricksMetrics {
    fn is_empty(&self) -> bool {
        self.photon_total_time_ms.is_none()
            && self.compilation_time_ms.is_none()
            && self.execution_time_ms.is_none()
            && self.result_fetch_time_ms.is_none()
            && self.pruned_files_count.is_none()
            && self.read_files_count.is_none()
            && self.read_cache_bytes.is_none()
            && self.read_remote_bytes.is_none()
            && self.rows_produced_count.is_none()
    }
}

/// Extract Photon, timing, and file-pruning metrics from one query-history
/// entry.
pub fn parse_metrics(entry: &Value) -> DatabricksMetrics {
    let metric = |field: &str| entry.get("metrics")?.get(field).and_then(uint);
    DatabricksMetrics {
        photon_total_time_ms: metric("photon_total_time_ms"),
        compilation_time_ms: metric("compilation_time_ms"),
        execution_time_ms: metric("execution_time_ms"),
        result_fetch_time_ms: metric("result_fetch_time_ms"),
        pruned_files_count: metric("pruned_files_count"),
        read_files_count: metric("read_files_count"),
        read_cache_bytes: metric("read_cache_bytes"),
        read_remote_bytes: metric("read_remote_bytes"),
        rows_produced_count: metric("rows_produced_count"),
    }
}

/// Server statistics for a single statement's query-history entry.
pub fn statement_statistics(entry: &Value) -> ServerStatistics {
    let metric = |field: &str| entry.get("metrics")?.get(field).and_then(uint);
    let extracted = parse_metrics(entry);
    let extents_total = match (extracted.read_files_count, extracted.pruned_files_count) {
        (Some(read), Some(pruned)) => Some(read.saturating_add(pruned)),
        _ => None,
    };
    let mut raw = entry.clone();
    if !extracted.is_empty()
        && let Some(obj) = raw.as_object_mut()
        && let Ok(val) = serde_json::to_value(&extracted)
    {
        obj.insert("extracted_metrics".to_string(), val);
    }
    ServerStatistics {
        request_id: text(entry, "query_id").map(str::to_string),
        statement_type: text(entry, "statement_type").map(str::to_string),
        server_duration_ms: metric("total_time_ms").map(|ms| ms as f64),
        bytes_scanned: metric("read_bytes"),
        rows_scanned: metric("rows_read_count"),
        bytes_written: metric("write_remote_bytes"),
        bytes_spilled: metric("spill_to_disk_bytes"),
        partitions_scanned: metric("read_partitions_count"),
        extents_scanned: extracted.read_files_count,
        extents_total,
        shards_hot_hit_bytes: extracted.read_cache_bytes,
        shards_hot_miss_bytes: extracted.read_remote_bytes,
        result_rows: entry
            .get("rows_produced")
            .and_then(uint)
            .or(extracted.rows_produced_count),
        cache_hit: entry
            .get("metrics")
            .and_then(|m| m.get("result_from_cache"))
            .and_then(Value::as_bool),
        queued_ms: entry.get("metrics").and_then(queued_ms).map(|ms| ms as f64),
        raw_json: raw.to_string(),
        ..ServerStatistics::default()
    }
}

/// Server statistics summed over a run's statements. A figure one statement
/// did not report is left out, because a partial sum would look complete.
pub fn run_statistics(entries: &[Value]) -> ServerStatistics {
    if let [only] = entries {
        return statement_statistics(only);
    }
    let mut stats = ServerStatistics::default();
    if entries.is_empty() {
        return stats;
    }
    let sum = |field: &str| -> Option<u64> {
        entries
            .iter()
            .map(|e| e.get("metrics")?.get(field).and_then(uint))
            .sum()
    };
    stats.server_duration_ms = sum("total_time_ms").map(|ms| ms as f64);
    stats.bytes_scanned = sum("read_bytes");
    stats.rows_scanned = sum("rows_read_count");
    stats.bytes_written = sum("write_remote_bytes");
    stats.bytes_spilled = sum("spill_to_disk_bytes");
    stats.partitions_scanned = sum("read_partitions_count");
    stats.extents_scanned = sum("read_files_count");
    stats.extents_total = match (sum("read_files_count"), sum("pruned_files_count")) {
        (Some(read), Some(pruned)) => Some(read.saturating_add(pruned)),
        _ => None,
    };
    stats.shards_hot_hit_bytes = sum("read_cache_bytes");
    stats.shards_hot_miss_bytes = sum("read_remote_bytes");
    stats.result_rows = entries
        .iter()
        .map(|e| {
            e.get("rows_produced")
                .and_then(uint)
                .or_else(|| e.get("metrics")?.get("rows_produced_count").and_then(uint))
        })
        .sum();
    // The run came from the cache only if all of it did.
    stats.cache_hit = entries
        .iter()
        .map(|e| e.get("metrics")?.get("result_from_cache")?.as_bool())
        .collect::<Option<Vec<bool>>>()
        .map(|hits| hits.into_iter().all(|hit| hit));
    stats.queued_ms = entries
        .iter()
        .map(|e| queued_ms(e.get("metrics")?))
        .sum::<Option<u64>>()
        .map(|ms| ms as f64);
    stats.raw_json = Value::Array(entries.to_vec()).to_string();
    stats
}

/// Time between entering a queue and the start of compilation. The queue
/// fields are absent when the statement never waited, but also when nothing
/// was measured, so their absence is "unknown", not zero.
fn queued_ms(metrics: &Value) -> Option<u64> {
    let at = |field: &str| metrics.get(field).and_then(uint).filter(|t| *t > 0);
    let queued = [
        at("provisioning_queue_start_timestamp"),
        at("overloading_queue_start_timestamp"),
    ]
    .into_iter()
    .flatten()
    .min()?;
    at("query_compilation_start_timestamp")?.checked_sub(queued)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_leave_their_path_segment() {
        assert_eq!(
            full_name_segment(&["main", "a/b", "t?x#y%"]),
            "main.a%2Fb.t%3Fx%23y%25"
        );
        assert_eq!(statement_path("../x"), "/api/2.0/sql/statements/..%2Fx");
    }

    #[test]
    fn a_submit_never_waits_and_names_its_context() {
        let mut target = Target {
            warehouse_id: "w1".into(),
            catalog: Some("main".into()),
            schema: None,
        };
        let body = submit_body(&target, "SELECT 1", Delivery::ArrowLinks, None);
        assert_eq!(body["wait_timeout"], "0s");
        assert_eq!(body["on_wait_timeout"], "CONTINUE");
        assert_eq!(body["disposition"], "EXTERNAL_LINKS");
        assert_eq!(body["format"], "ARROW_STREAM");
        assert_eq!(body["catalog"], "main");
        assert!(body.get("schema").is_none());
        assert!(body.get("row_limit").is_none());
        target.schema = Some("s".into());
        let body = submit_body(&target, "SELECT 1", Delivery::InlineJson, Some(500));
        assert_eq!(body["format"], "JSON_ARRAY");
        assert_eq!(body["schema"], "s");
        assert_eq!(body["row_limit"], 500);
    }

    #[test]
    fn error_bodies_in_every_documented_form() {
        let full = br#"{"error_code":"PERMISSION_DENIED","message":"no","details":[
            {"@type":"type.googleapis.com/google.rpc.RequestInfo","request_id":"r-1"},
            {"@type":"type.googleapis.com/google.rpc.RetryInfo","retry_delay":"3.5s"}]}"#;
        let error = ApiError::parse(403, None, full);
        assert_eq!(
            error.describe(),
            "no (PERMISSION_DENIED, HTTP 403, request r-1)"
        );
        assert_eq!(error.retry_after, Some(Duration::from_millis(3500)));

        let numeric = ApiError::parse(400, Some("7"), br#"{"error_code":400,"message":"bad"}"#);
        assert_eq!(numeric.code.as_deref(), Some("400"));
        assert_eq!(numeric.retry_after, Some(Duration::from_secs(7)));

        let page = ApiError::parse(502, None, b"<html>secret markup</html>");
        assert_eq!(page.describe(), "the server gave no reason (HTTP 502)");
        assert!(page.is_transient() && !page.is_refusal());
    }

    #[test]
    fn positions_are_found_and_moved_to_the_script() {
        let message =
            "[PARSE_SYNTAX_ERROR] Syntax error at or near 'FRM'. SQLSTATE: 42601 (line 2, pos 3)";
        let at = error_position(message).unwrap();
        assert_eq!(at, Position { line: 2, column: 3 });
        assert_eq!(
            error_position("[X] no such table; line 1 pos 14"),
            Some(Position {
                line: 1,
                column: 14
            })
        );
        assert_eq!(error_position("offline since line x, line 3"), None);

        let script = "SELECT 1;\n  SELECT *\nFRM t";
        let start = script.find("SELECT *").unwrap();
        assert_eq!(script_position(script, start, at), (3, 4));
        let first = Position { line: 1, column: 7 };
        assert_eq!(script_position(script, start, first), (2, 10));
    }

    #[test]
    fn a_link_never_shows_its_address() {
        let link = Link {
            url: "https://bucket.test/x?sig=hush".into(),
            expires: None,
            chunk: 0,
            rows: None,
        };
        assert!(!format!("{link:?}").contains("hush"));
        assert!(link.is_fresh(Utc::now(), Duration::from_secs(30)));
        let stale = Link {
            expires: Some(Utc::now()),
            ..link
        };
        assert!(!stale.is_fresh(Utc::now(), Duration::from_secs(30)));
    }

    #[test]
    fn statistics_are_summed_only_when_every_statement_reports() {
        let entry = |id: &str, metrics: Value| json!({"query_id": id, "metrics": metrics});
        let a = entry(
            "a",
            json!({"read_bytes": 10, "rows_read_count": "4", "result_from_cache": true,
                   "provisioning_queue_start_timestamp": 1000,
                   "query_compilation_start_timestamp": 1250}),
        );
        let b = entry("b", json!({"read_bytes": 5, "result_from_cache": false}));
        let one = run_statistics(std::slice::from_ref(&a));
        assert_eq!(one.rows_scanned, Some(4));
        assert_eq!(one.queued_ms, Some(250.0));
        assert_eq!(one.cache_hit, Some(true));
        assert_eq!(one.bytes_billed, None);
        let both = run_statistics(&[a.clone(), b]);
        assert_eq!(both.bytes_scanned, Some(15));
        assert_eq!(both.rows_scanned, None);
        assert_eq!(both.queued_ms, None);
        assert_eq!(both.cache_hit, Some(false));

        let history = json!({"res": [a]});
        assert!(history_entries(&history, &["a".into()]).is_some());
        assert!(history_entries(&history, &["a".into(), "b".into()]).is_none());
    }

    #[test]
    fn photon_timing_and_file_pruning_metrics_are_extracted() {
        let entry = json!({
            "query_id": "stmt-9",
            "statement_type": "SELECT",
            "metrics": {
                "total_time_ms": 1200,
                "photon_total_time_ms": "450",
                "compilation_time_ms": 120,
                "execution_time_ms": 800,
                "result_fetch_time_ms": 80,
                "pruned_files_count": 42,
                "read_files_count": 8,
                "read_cache_bytes": 1024,
                "read_remote_bytes": 4096,
                "rows_produced_count": "25",
                "read_bytes": 5120
            }
        });
        let metrics = parse_metrics(&entry);
        assert_eq!(metrics.photon_total_time_ms, Some(450));
        assert_eq!(metrics.compilation_time_ms, Some(120));
        assert_eq!(metrics.execution_time_ms, Some(800));
        assert_eq!(metrics.result_fetch_time_ms, Some(80));
        assert_eq!(metrics.pruned_files_count, Some(42));
        assert_eq!(metrics.read_files_count, Some(8));
        assert_eq!(metrics.read_cache_bytes, Some(1024));
        assert_eq!(metrics.read_remote_bytes, Some(4096));
        assert_eq!(metrics.rows_produced_count, Some(25));

        let stats = statement_statistics(&entry);
        assert_eq!(stats.request_id.as_deref(), Some("stmt-9"));
        assert_eq!(stats.statement_type.as_deref(), Some("SELECT"));
        assert_eq!(stats.server_duration_ms, Some(1200.0));
        assert_eq!(stats.result_rows, Some(25));
        assert_eq!(stats.extents_scanned, Some(8));
        assert_eq!(stats.extents_total, Some(50));
        assert_eq!(stats.shards_hot_hit_bytes, Some(1024));
        assert_eq!(stats.shards_hot_miss_bytes, Some(4096));
        let raw: Value = serde_json::from_str(&stats.raw_json).unwrap();
        assert_eq!(raw["extracted_metrics"]["photon_total_time_ms"], 450);
        assert_eq!(raw["extracted_metrics"]["pruned_files_count"], 42);
        assert_eq!(raw["extracted_metrics"]["result_fetch_time_ms"], 80);
    }

    #[test]
    fn waits_grow_to_a_cap() {
        assert_eq!(poll_delay(0), Duration::from_millis(200));
        assert_eq!(poll_delay(40), Duration::from_secs(2));
        assert_eq!(retry_delay(0, None), Duration::from_millis(500));
        assert_eq!(
            retry_delay(0, Some(Duration::from_secs(900))),
            Duration::from_secs(10)
        );
    }
}
