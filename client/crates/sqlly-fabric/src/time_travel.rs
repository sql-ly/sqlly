//! Zero-CU OneLake `Files/` preview and Delta table time-travel history.
//!
//! Reads `_delta_log/*.json` commit records directly over read-only OneLake
//! requests to surface full commit history, operation metrics, schema evolution
//! diffs, and ready-to-run `FOR TIMESTAMP AS OF` SQL — and decodes Parquet,
//! CSV, JSON, and text files from `Files/` without ever starting Spark.

use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
use chrono::{DateTime, TimeZone, Utc};
use parquet::file::reader::{FileReader, SerializedFileReader};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::delta_log::LogStore;
use crate::export::{csv_field, md_cell};
use crate::model::FactSource;
use crate::rest::ApiError;
use crate::workspace_meta::normalize_files_path;

/// One commit from `_delta_log/<version>.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaCommit {
    pub version: u64,
    pub timestamp: Option<DateTime<Utc>>,
    pub operation: Option<String>,
    pub operation_parameters: BTreeMap<String, String>,
    pub operation_metrics: BTreeMap<String, String>,
    pub user_name: Option<String>,
    pub engine_info: Option<String>,
    pub files_added: u64,
    pub bytes_added: u64,
    pub files_removed: u64,
    pub bytes_removed: u64,
    pub schema_changed: bool,
    pub columns: Option<Vec<(String, String)>>,
}

/// Commit history of a Delta table, newest commit first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaHistoryReport {
    pub table_name: String,
    pub commits: Vec<DeltaCommit>,
    pub truncated: bool,
    pub earliest_version: Option<u64>,
    pub latest_version: Option<u64>,
    pub source: FactSource,
}

/// Schema difference between two Delta commits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaVersionDiff {
    pub from_version: u64,
    pub to_version: u64,
    pub added: Vec<(String, String)>,
    pub removed: Vec<(String, String)>,
    pub type_changed: Vec<(String, String, String)>,
}

const MAX_COMMIT_BYTES: u64 = 4 * 1024 * 1024;

/// Read up to `max_commits` most-recent JSON commit files from
/// `<table_dir>/_delta_log/` without starting Spark.
pub async fn read_delta_history<S: LogStore + ?Sized>(
    store: &S,
    table_dir: &str,
    max_commits: usize,
) -> Result<DeltaHistoryReport, ApiError> {
    let table_name = table_dir
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(table_dir)
        .to_string();
    let log_dir = format!("{}/_delta_log", table_dir.trim_end_matches('/'));
    let listing = store.list(&log_dir).await?;

    let mut versions: Vec<(u64, String)> = listing
        .entries
        .iter()
        .filter(|e| !e.is_dir)
        .filter_map(|e| {
            let name = e.file_name();
            if name.len() == 25 && name.ends_with(".json") {
                name[..20]
                    .parse::<u64>()
                    .ok()
                    .map(|v| (v, name.to_string()))
            } else {
                None
            }
        })
        .collect();
    versions.sort_by_key(|a| std::cmp::Reverse(a.0));

    let earliest_version = versions.last().map(|(v, _)| *v);
    let latest_version = versions.first().map(|(v, _)| *v);
    let cap = max_commits.max(1);
    let truncated = versions.len() > cap || !listing.complete;
    versions.truncate(cap);

    let mut commits = Vec::with_capacity(versions.len());
    for (version, name) in versions {
        let path = format!("{log_dir}/{name}");
        let raw = store.read(&path, Some(MAX_COMMIT_BYTES)).await?;
        commits.push(parse_commit_json(version, &raw));
    }

    Ok(DeltaHistoryReport {
        table_name,
        commits,
        truncated,
        earliest_version,
        latest_version,
        source: FactSource::OneLake,
    })
}

fn parse_commit_json(version: u64, bytes: &[u8]) -> DeltaCommit {
    let mut commit = DeltaCommit {
        version,
        timestamp: None,
        operation: None,
        operation_parameters: BTreeMap::new(),
        operation_metrics: BTreeMap::new(),
        user_name: None,
        engine_info: None,
        files_added: 0,
        bytes_added: 0,
        files_removed: 0,
        bytes_removed: 0,
        schema_changed: false,
        columns: None,
    };

    let text = String::from_utf8_lossy(bytes);
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(ci) = v.get("commitInfo") {
            if let Some(ms) = ci.get("timestamp").and_then(Value::as_i64) {
                commit.timestamp = Utc.timestamp_millis_opt(ms).single();
            }
            commit.operation = ci
                .get("operation")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            commit.user_name = ci
                .get("userName")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            commit.engine_info = ci
                .get("engineInfo")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            if let Some(obj) = ci.get("operationParameters").and_then(Value::as_object) {
                for (k, val) in obj {
                    commit
                        .operation_parameters
                        .insert(k.clone(), compact_val(val));
                }
            }
            if let Some(obj) = ci.get("operationMetrics").and_then(Value::as_object) {
                for (k, val) in obj {
                    commit.operation_metrics.insert(k.clone(), compact_val(val));
                }
            }
        }
        if let Some(add) = v.get("add") {
            commit.files_added += 1;
            if let Some(sz) = add.get("size").and_then(Value::as_u64) {
                commit.bytes_added = commit.bytes_added.saturating_add(sz);
            }
        }
        if let Some(rem) = v.get("remove") {
            commit.files_removed += 1;
            if let Some(sz) = rem.get("size").and_then(Value::as_u64) {
                commit.bytes_removed = commit.bytes_removed.saturating_add(sz);
            }
        }
        if let Some(md) = v.get("metaData")
            && let Some(schema_str) = md.get("schemaString").and_then(Value::as_str)
            && let Ok(schema) = serde_json::from_str::<Value>(schema_str)
            && let Some(fields) = schema.get("fields").and_then(Value::as_array)
        {
            let cols: Vec<(String, String)> = fields
                .iter()
                .filter_map(|f| {
                    let name = f.get("name").and_then(Value::as_str)?.to_string();
                    let ty = f.get("type").map(compact_val).unwrap_or_default();
                    Some((name, ty))
                })
                .collect();
            commit.schema_changed = true;
            commit.columns = Some(cols);
        }
    }
    commit
}

fn compact_val(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

/// Diff the effective schema at `from_version` against `to_version` using
/// schema snapshots recorded in `history`.
pub fn diff_commit_schemas(
    history: &DeltaHistoryReport,
    from_version: u64,
    to_version: u64,
) -> Option<SchemaVersionDiff> {
    let schema_at = |target: u64| -> Option<&[(String, String)]> {
        history
            .commits
            .iter()
            .filter(|c| c.version <= target)
            .max_by_key(|c| c.version)
            .and_then(|_| {
                history
                    .commits
                    .iter()
                    .filter(|c| c.version <= target && c.columns.is_some())
                    .max_by_key(|c| c.version)
                    .and_then(|c| c.columns.as_deref())
            })
    };

    let from_cols = schema_at(from_version)?;
    let to_cols = schema_at(to_version)?;

    let from_map: BTreeMap<&str, &str> = from_cols
        .iter()
        .map(|(n, t)| (n.as_str(), t.as_str()))
        .collect();
    let to_map: BTreeMap<&str, &str> = to_cols
        .iter()
        .map(|(n, t)| (n.as_str(), t.as_str()))
        .collect();

    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut type_changed = Vec::new();

    for (name, ty) in &to_map {
        match from_map.get(name) {
            None => added.push(((*name).to_string(), (*ty).to_string())),
            Some(old_ty) if old_ty != ty => type_changed.push((
                (*name).to_string(),
                (*old_ty).to_string(),
                (*ty).to_string(),
            )),
            _ => {}
        }
    }
    for (name, ty) in &from_map {
        if !to_map.contains_key(name) {
            removed.push(((*name).to_string(), (*ty).to_string()));
        }
    }

    Some(SchemaVersionDiff {
        from_version,
        to_version,
        added,
        removed,
        type_changed,
    })
}

/// Generate a copy-ready Fabric Warehouse / SQL Analytics Endpoint time-travel
/// query for a Delta commit, alongside the Spark SQL `VERSION AS OF` equivalent.
pub fn time_travel_sql(schema: &str, table: &str, commit: &DeltaCommit) -> String {
    let s = schema.replace(']', "]]");
    let t = table.replace(']', "]]");
    if let Some(ts) = commit.timestamp {
        format!(
            "-- Delta version {} ({})\n-- Spark SQL: SELECT * FROM `{}`.`{}` VERSION AS OF {} LIMIT 100;\nSELECT TOP (100) *\nFROM [{}].[{}]\nOPTION (FOR TIMESTAMP AS OF '{}');\n",
            commit.version,
            commit.operation.as_deref().unwrap_or("COMMIT"),
            schema.replace('`', "``"),
            table.replace('`', "``"),
            commit.version,
            s,
            t,
            ts.format("%Y-%m-%dT%H:%M:%S%.3f")
        )
    } else {
        format!(
            "-- Delta version {} (no commitInfo timestamp recorded)\n-- Spark SQL: SELECT * FROM `{}`.`{}` VERSION AS OF {} LIMIT 100;\nSELECT TOP (100) *\nFROM [{}].[{}];\n",
            commit.version,
            schema.replace('`', "``"),
            table.replace('`', "``"),
            commit.version,
            s,
            t
        )
    }
}

pub fn delta_history_to_csv(report: &DeltaHistoryReport) -> String {
    let mut out = String::from(
        "version,timestamp_utc,operation,user,files_added,bytes_added,files_removed,bytes_removed,schema_changed\n",
    );
    for c in &report.commits {
        let ts = c.timestamp.map(|t| t.to_rfc3339()).unwrap_or_default();
        let cells = [
            c.version.to_string(),
            csv_field(&ts),
            csv_field(c.operation.as_deref().unwrap_or("")),
            csv_field(c.user_name.as_deref().unwrap_or("")),
            c.files_added.to_string(),
            c.bytes_added.to_string(),
            c.files_removed.to_string(),
            c.bytes_removed.to_string(),
            c.schema_changed.to_string(),
        ];
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

pub fn delta_history_to_markdown(report: &DeltaHistoryReport) -> String {
    let mut out = format!(
        "# Delta Commit History: `{}`\n\nShowing **{}** commit(s){}.\n\n| Version | Timestamp (UTC) | Operation | +Files | -Files | Schema |\n|---:|---|---|---:|---:|---|\n",
        report.table_name.replace('`', "'"),
        report.commits.len(),
        if report.truncated { " (truncated)" } else { "" }
    );
    for c in &report.commits {
        let ts = c
            .timestamp
            .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_else(|| "—".into());
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            c.version,
            md_cell(&ts),
            md_cell(c.operation.as_deref().unwrap_or("—")),
            c.files_added,
            c.files_removed,
            if c.schema_changed { "Changed" } else { "—" },
        ));
    }
    out
}

pub fn delta_history_to_json(report: &DeltaHistoryReport) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report)
}

// ---------------------------------------------------------------------------
// Zero-CU OneLake Files/ preview (Parquet, CSV, JSON, NDJSON, Text)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilePreviewFormat {
    Parquet,
    Csv,
    JsonLines,
    Json,
    Text,
    Binary,
}

impl FilePreviewFormat {
    pub fn label(self) -> &'static str {
        match self {
            Self::Parquet => "Parquet",
            Self::Csv => "CSV",
            Self::JsonLines => "JSON Lines",
            Self::Json => "JSON",
            Self::Text => "Text",
            Self::Binary => "Binary",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParquetStats {
    pub num_rows: i64,
    pub num_row_groups: usize,
    pub created_by: Option<String>,
    pub compression_codecs: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePreview {
    pub path: String,
    pub format: FilePreviewFormat,
    pub bytes_read: usize,
    pub truncated: bool,
    pub columns: Vec<(String, String)>,
    pub rows: Vec<Vec<String>>,
    pub text_preview: Option<String>,
    pub parquet_stats: Option<ParquetStats>,
}

/// Read and decode a file under OneLake `Files/` with a byte cap and row cap.
pub async fn preview_onelake_file<S: LogStore + ?Sized>(
    store: &S,
    relative_path: &str,
    max_bytes: u64,
    max_rows: usize,
) -> Result<FilePreview, ApiError> {
    let path = normalize_files_path(relative_path)?;
    let raw = store.read(&path, Some(max_bytes)).await?;
    Ok(preview_onelake_bytes(&path, &raw, max_rows))
}

/// Pure decoder for OneLake `Files/` previews (Parquet, CSV, NDJSON, JSON, text).
pub fn preview_onelake_bytes(path: &str, bytes: &[u8], max_rows: usize) -> FilePreview {
    let lower = path.to_ascii_lowercase();
    let max_rows = max_rows.max(1);

    if (lower.ends_with(".parquet") || bytes.starts_with(b"PAR1"))
        && let Some(preview) = decode_parquet_preview(path, bytes, max_rows)
    {
        return preview;
    }

    let Ok(text) = std::str::from_utf8(bytes) else {
        return FilePreview {
            path: path.to_string(),
            format: FilePreviewFormat::Binary,
            bytes_read: bytes.len(),
            truncated: false,
            columns: Vec::new(),
            rows: Vec::new(),
            text_preview: Some(format!("Binary file ({} bytes)", bytes.len())),
            parquet_stats: None,
        };
    };

    if lower.ends_with(".csv") || lower.ends_with(".tsv") {
        let delim = if lower.ends_with(".tsv") { '\t' } else { ',' };
        return decode_csv_preview(path, text, delim, max_rows);
    }

    if lower.ends_with(".jsonl") || lower.ends_with(".ndjson") {
        return decode_jsonl_preview(path, text, max_rows);
    }

    if lower.ends_with(".json") {
        if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(text) {
            return decode_json_array_preview(path, bytes.len(), &arr, max_rows);
        }
        return FilePreview {
            path: path.to_string(),
            format: FilePreviewFormat::Json,
            bytes_read: bytes.len(),
            truncated: text.lines().count() > max_rows,
            columns: Vec::new(),
            rows: Vec::new(),
            text_preview: Some(text.lines().take(max_rows).collect::<Vec<_>>().join("\n")),
            parquet_stats: None,
        };
    }

    FilePreview {
        path: path.to_string(),
        format: FilePreviewFormat::Text,
        bytes_read: bytes.len(),
        truncated: text.lines().count() > max_rows,
        columns: Vec::new(),
        rows: Vec::new(),
        text_preview: Some(text.lines().take(max_rows).collect::<Vec<_>>().join("\n")),
        parquet_stats: None,
    }
}

fn decode_parquet_preview(path: &str, bytes: &[u8], max_rows: usize) -> Option<FilePreview> {
    let reader = SerializedFileReader::new(Bytes::copy_from_slice(bytes)).ok()?;
    let meta = reader.metadata();
    let file_meta = meta.file_metadata();
    let schema = file_meta.schema_descr();

    let columns: Vec<(String, String)> = schema
        .columns()
        .iter()
        .map(|c| (c.name().to_string(), format!("{:?}", c.physical_type())))
        .collect();

    let mut codecs = BTreeSet::new();
    for rg in meta.row_groups() {
        for col in rg.columns() {
            codecs.insert(format!("{:?}", col.compression()));
        }
    }

    let stats = ParquetStats {
        num_rows: file_meta.num_rows(),
        num_row_groups: meta.num_row_groups(),
        created_by: file_meta.created_by().map(ToString::to_string),
        compression_codecs: codecs.into_iter().collect(),
    };

    let mut rows = Vec::new();
    if let Ok(iter) = reader.get_row_iter(None) {
        for row in iter.take(max_rows).flatten() {
            let vals: Vec<String> = row
                .get_column_iter()
                .map(|(_, field)| field.to_string())
                .collect();
            rows.push(vals);
        }
    }

    Some(FilePreview {
        path: path.to_string(),
        format: FilePreviewFormat::Parquet,
        bytes_read: bytes.len(),
        truncated: stats.num_rows as usize > rows.len(),
        columns,
        rows,
        text_preview: None,
        parquet_stats: Some(stats),
    })
}

fn decode_csv_preview(path: &str, text: &str, delim: char, max_rows: usize) -> FilePreview {
    let mut lines = text.lines();
    let header_line = lines.next().unwrap_or("");
    let columns: Vec<(String, String)> = split_delimited_line(header_line, delim)
        .into_iter()
        .map(|h| (h, "string".into()))
        .collect();
    let mut rows = Vec::new();
    let mut truncated = false;
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        if rows.len() >= max_rows {
            truncated = true;
            break;
        }
        rows.push(split_delimited_line(line, delim));
    }
    FilePreview {
        path: path.to_string(),
        format: FilePreviewFormat::Csv,
        bytes_read: text.len(),
        truncated,
        columns,
        rows,
        text_preview: None,
        parquet_stats: None,
    }
}

fn split_delimited_line(line: &str, delim: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            in_quotes = true;
        } else if c == delim {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out
}

fn decode_jsonl_preview(path: &str, text: &str, max_rows: usize) -> FilePreview {
    let mut objects = Vec::new();
    let mut truncated = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if objects.len() >= max_rows {
            truncated = true;
            break;
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            objects.push(v);
        }
    }
    let mut p = decode_json_array_preview(path, text.len(), &objects, max_rows);
    p.format = FilePreviewFormat::JsonLines;
    p.truncated = p.truncated || truncated;
    p
}

fn decode_json_array_preview(
    path: &str,
    bytes_read: usize,
    arr: &[Value],
    max_rows: usize,
) -> FilePreview {
    let mut col_names = BTreeSet::new();
    for item in arr.iter().take(max_rows) {
        if let Some(obj) = item.as_object() {
            for k in obj.keys() {
                col_names.insert(k.clone());
            }
        }
    }
    let col_list: Vec<String> = col_names.into_iter().collect();
    let columns: Vec<(String, String)> = col_list
        .iter()
        .map(|c| (c.clone(), "json".into()))
        .collect();
    let rows: Vec<Vec<String>> = arr
        .iter()
        .take(max_rows)
        .map(|item| {
            col_list
                .iter()
                .map(|c| item.get(c).map(compact_val).unwrap_or_default())
                .collect()
        })
        .collect();
    FilePreview {
        path: path.to_string(),
        format: FilePreviewFormat::Json,
        bytes_read,
        truncated: arr.len() > max_rows,
        columns,
        rows,
        text_preview: None,
        parquet_stats: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sample_delta::LogBuilder;
    use chrono::Duration;

    #[tokio::test]
    async fn reads_delta_commit_history_and_diffs_schema_versions() {
        let t0 = Utc::now() - Duration::hours(2);
        let mut b = LogBuilder::new("Tables/orders", t0);
        b.create(
            &[("id", "long"), ("amount", "double")],
            &[],
            &[],
            (2, 5, &[], &[]),
        );
        b.at(t0 + Duration::hours(1));
        b.write("WRITE", &[("part-1.parquet", 12_000)], &[]);
        // Append a v2 commit with an evolved schema adding `region`.
        let v2 = r#"{"commitInfo":{"timestamp":1730000000000,"operation":"MERGE","userName":"alice@contoso.com"}}
{"metaData":{"id":"m","format":{"provider":"parquet"},"schemaString":"{\"type\":\"struct\",\"fields\":[{\"name\":\"id\",\"type\":\"long\"},{\"name\":\"amount\",\"type\":\"decimal(18,2)\"},{\"name\":\"region\",\"type\":\"string\"}]}"}}"#;
        b.put_raw("00000000000000000002.json", v2.as_bytes());
        let store = b.store();

        let hist = read_delta_history(&store, "Tables/orders", 20)
            .await
            .unwrap();
        assert_eq!(hist.commits.len(), 3);
        assert_eq!(hist.commits[0].version, 2);
        assert_eq!(hist.commits[0].operation.as_deref(), Some("MERGE"));
        assert_eq!(
            hist.commits[0].user_name.as_deref(),
            Some("alice@contoso.com")
        );

        let diff = diff_commit_schemas(&hist, 0, 2).unwrap();
        assert_eq!(diff.added, vec![("region".into(), "string".into())]);
        assert_eq!(
            diff.type_changed,
            vec![("amount".into(), "double".into(), "decimal(18,2)".into())]
        );

        let sql = time_travel_sql("dbo", "orders", &hist.commits[0]);
        assert!(sql.contains("FOR TIMESTAMP AS OF"));
        assert!(sql.contains("VERSION AS OF 2"));
        assert!(delta_history_to_csv(&hist).contains("MERGE"));
        assert!(delta_history_to_markdown(&hist).contains("Delta Commit History"));
    }

    #[tokio::test]
    async fn decodes_csv_jsonl_and_real_parquet_files() {
        let csv = b"id,name\n1,\"Acme, Inc.\"\n2,Contoso\n";
        let p = preview_onelake_bytes("Files/raw/customers.csv", csv, 10);
        assert_eq!(p.format, FilePreviewFormat::Csv);
        assert_eq!(p.columns.len(), 2);
        assert_eq!(p.rows[0][1], "Acme, Inc.");

        let jl = b"{\"a\":1,\"b\":\"x\"}\n{\"a\":2,\"b\":\"y\"}\n";
        let pj = preview_onelake_bytes("Files/raw/events.jsonl", jl, 10);
        assert_eq!(pj.format, FilePreviewFormat::JsonLines);
        assert_eq!(pj.rows.len(), 2);

        // Real Parquet file built by the sample_delta checkpoint encoder!
        let mut b = LogBuilder::new("Tables/t", Utc::now());
        b.create(&[("id", "long")], &[], &[], (2, 5, &[], &[]));
        b.write("WRITE", &[("part-0.parquet", 4096)], &[]);
        b.checkpoint(crate::sample_delta::CheckpointFile::Single);
        let store = b.store();
        let pq_bytes = store
            .read(
                "Tables/t/_delta_log/00000000000000000001.checkpoint.parquet",
                Some(1024 * 1024),
            )
            .await
            .unwrap();
        let pp = preview_onelake_bytes("Files/export/sample.parquet", &pq_bytes, 5);
        assert_eq!(pp.format, FilePreviewFormat::Parquet);
        assert!(pp.parquet_stats.as_ref().unwrap().num_rows > 0);
        assert!(!pp.columns.is_empty());
        assert!(!pp.rows.is_empty());
    }
}
