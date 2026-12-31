//! Kusto response shapes: column types, cell values, the v2 frames' side
//! tables (query properties, completion information), the v1 management
//! response, and the service's error payloads.
//!
//! Type fidelity rules:
//!
//! - `bool` → `Bool`; `int` / `long` → `I64`; `real` → `F64`, except NaN and
//!   ±Infinity, which stay as their text (`NaN`, `Infinity`, `-Infinity`)
//!   because a non-finite float does not survive the JSON event wire.
//! - `decimal` keeps the service's exact digits as text (Kusto decimals
//!   carry up to 34 significant digits, more than `f64`).
//! - `datetime` keeps the ISO-8601 text exactly as sent (100 ns precision,
//!   always UTC); `timespan` keeps Kusto's `[-][d.]hh:mm:ss[.fffffff]` text;
//!   `guid` keeps its text.
//! - `dynamic` becomes compact JSON text, except a dynamic string, whose
//!   text is shown as-is (the Azure Data Explorer convention).
//!
//! Every column keeps its Kusto type name in `ResultColumn::data_type`
//! (`dynamic`, `datetime`, `timespan`, …), so downstream surfaces can tell a
//! JSON-bearing cell from plain text.

use serde_json::Value;
use sqlly_core::{CellValue, ResultColumn, ResultVisualization, ServerStatistics};

/// A column as the service declared it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KustoColumn {
    pub name: String,
    /// Kusto type name, lower-case (`long`, `dynamic`, …).
    pub kind: String,
}

impl KustoColumn {
    pub fn to_result_column(&self) -> ResultColumn {
        ResultColumn {
            name: self.name.clone(),
            data_type: self.kind.clone(),
            nullable: true,
        }
    }
}

/// The Kusto type name for a v1 `DataType` (.NET name) when no `ColumnType`
/// is given.
pub fn kusto_type_for_clr(data_type: &str) -> String {
    match data_type.trim_start_matches("System.") {
        "Boolean" | "SByte" => "bool",
        "Int32" => "int",
        "Int64" => "long",
        "Double" | "Single" => "real",
        "Decimal" | "SqlDecimal" | "Data.SqlTypes.SqlDecimal" => "decimal",
        "DateTime" => "datetime",
        "TimeSpan" => "timespan",
        "Guid" => "guid",
        "Object" => "dynamic",
        "String" => "string",
        other => return other.to_ascii_lowercase(),
    }
    .to_string()
}

/// Normalize a declared type name (`Int64`, `long`, `System.Int64`).
pub fn normalize_type(column_type: Option<&str>, data_type: Option<&str>) -> String {
    match column_type.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => match t.to_ascii_lowercase().as_str() {
            "boolean" => "bool".to_string(),
            "int32" => "int".to_string(),
            "int64" => "long".to_string(),
            "double" => "real".to_string(),
            "date" => "datetime".to_string(),
            "time" => "timespan".to_string(),
            "uuid" | "uniqueid" => "guid".to_string(),
            other => other.to_string(),
        },
        None => kusto_type_for_clr(data_type.unwrap_or("string")),
    }
}

/// Parse a `Columns` array (v2 `ColumnName`/`ColumnType`, v1 also
/// `DataType`).
pub fn parse_columns(columns: &Value) -> Vec<KustoColumn> {
    columns
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|c| KustoColumn {
                    name: c
                        .get("ColumnName")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    kind: normalize_type(
                        c.get("ColumnType").and_then(Value::as_str),
                        c.get("DataType").and_then(Value::as_str),
                    ),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// One cell for a column of type `kind`.
pub fn cell(kind: &str, value: &Value) -> CellValue {
    if value.is_null() {
        return CellValue::Null;
    }
    match kind {
        "bool" => match value {
            Value::Bool(b) => CellValue::Bool(*b),
            Value::Number(n) => CellValue::Bool(n.as_i64().is_some_and(|n| n != 0)),
            Value::String(s) => match s.to_ascii_lowercase().as_str() {
                "true" | "1" => CellValue::Bool(true),
                "false" | "0" => CellValue::Bool(false),
                _ => CellValue::String(s.clone()),
            },
            other => CellValue::String(other.to_string()),
        },
        "int" | "long" => match value {
            Value::Number(n) => match n.as_i64() {
                Some(i) => CellValue::I64(i),
                None => CellValue::String(n.to_string()),
            },
            Value::String(s) => s
                .trim()
                .parse::<i64>()
                .map(CellValue::I64)
                .unwrap_or_else(|_| CellValue::String(s.clone())),
            other => CellValue::String(other.to_string()),
        },
        "real" => real_cell(value),
        "decimal" => match value {
            Value::String(s) => CellValue::String(s.clone()),
            Value::Number(n) => CellValue::String(n.to_string()),
            other => CellValue::String(other.to_string()),
        },
        "dynamic" => match value {
            Value::String(s) => CellValue::String(s.clone()),
            other => CellValue::String(other.to_string()),
        },
        // string, datetime, timespan, guid and anything newer: the text the
        // service sent, untouched.
        _ => match value {
            Value::String(s) => CellValue::String(s.clone()),
            Value::Bool(b) => CellValue::Bool(*b),
            Value::Number(n) => match n.as_i64() {
                Some(i) if kind == "string" => CellValue::String(i.to_string()),
                Some(i) => CellValue::I64(i),
                None => CellValue::String(n.to_string()),
            },
            other => CellValue::String(other.to_string()),
        },
    }
}

fn real_cell(value: &Value) -> CellValue {
    match value {
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.is_finite() => CellValue::F64(f),
            _ => CellValue::String(n.to_string()),
        },
        Value::String(s) => match s.trim() {
            "NaN" | "nan" => CellValue::String("NaN".to_string()),
            "Infinity" | "inf" | "+Infinity" => CellValue::String("Infinity".to_string()),
            "-Infinity" | "-inf" => CellValue::String("-Infinity".to_string()),
            other => match other.parse::<f64>() {
                Ok(f) if f.is_finite() => CellValue::F64(f),
                _ => CellValue::String(s.clone()),
            },
        },
        other => CellValue::String(other.to_string()),
    }
}

/// Convert one row (a JSON array) for `columns`. Missing trailing cells are
/// NULL; extra cells are ignored.
pub fn row_cells(columns: &[KustoColumn], row: &[Value]) -> Vec<CellValue> {
    columns
        .iter()
        .enumerate()
        .map(|(i, c)| row.get(i).map_or(CellValue::Null, |v| cell(&c.kind, v)))
        .collect()
}

/// A v2 `DataTable` frame header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableHeader {
    pub table_id: i64,
    pub kind: String,
    pub name: String,
    pub columns: Vec<KustoColumn>,
}

pub fn parse_table_header(value: &Value) -> TableHeader {
    TableHeader {
        table_id: value.get("TableId").and_then(Value::as_i64).unwrap_or(-1),
        kind: value
            .get("TableKind")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        name: value
            .get("TableName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        columns: value.get("Columns").map(parse_columns).unwrap_or_default(),
    }
}

/// The readable text of a `OneApiErrors` array or an inline row error
/// (`{"OneApiErrors":[{"error":{…}}]}`): each error's `@message` (the
/// detailed text), else its `message`, with the code.
pub fn one_api_errors_text(value: &Value) -> Option<String> {
    let errors = value
        .get("OneApiErrors")
        .unwrap_or(value)
        .as_array()?
        .iter()
        .filter_map(|e| error_object_text(e.get("error").unwrap_or(e)))
        .collect::<Vec<_>>();
    (!errors.is_empty()).then(|| errors.join("\n"))
}

fn error_object_text(error: &Value) -> Option<String> {
    let message = error
        .get("@message")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        .or_else(|| error.get("message").and_then(Value::as_str))?;
    let code = error.get("code").and_then(Value::as_str).unwrap_or("");
    Some(if code.is_empty() || message.contains(code) {
        message.to_string()
    } else {
        format!("{code}: {message}")
    })
}

/// The message of a failed HTTP response body (`{"error":{…}}` on v1/v2,
/// sometimes plain text).
pub fn http_error_text(status: u16, body: &str) -> String {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let from_json = parsed.as_ref().and_then(|v| {
        v.get("error")
            .and_then(error_object_text)
            .or_else(|| one_api_errors_text(v))
    });
    match from_json {
        Some(text) => text,
        None if body.trim().is_empty() => format!("the cluster answered HTTP {status}"),
        None => {
            let trimmed: String = body.trim().chars().take(2000).collect();
            format!("the cluster answered HTTP {status}: {trimmed}")
        }
    }
}

/// Whether a failed response is a sign-in problem rather than a query one.
pub fn is_authentication_status(status: u16) -> bool {
    status == 401
}

/// Whether a failed response says the principal lacks permission.
pub fn is_forbidden_status(status: u16) -> bool {
    status == 403
}

/// Parse a `timespan` (`[-][d.]hh:mm:ss[.fffffff]`) to milliseconds.
pub fn timespan_ms(text: &str) -> Option<f64> {
    let text = text.trim();
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let mut parts = text.split(':');
    let (head, minutes, seconds) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let (days, hours) = match head.split_once('.') {
        Some((d, h)) => (d.parse::<f64>().ok()?, h.parse::<f64>().ok()?),
        None => (0.0, head.parse::<f64>().ok()?),
    };
    let minutes = minutes.parse::<f64>().ok()?;
    let seconds = seconds.parse::<f64>().ok()?;
    let ms = ((days * 24.0 + hours) * 60.0 + minutes) * 60_000.0 + seconds * 1000.0;
    Some(if negative { -ms } else { ms })
}

fn u64_at(value: &Value, path: &[&str]) -> Option<u64> {
    let mut cursor = value;
    for key in path {
        cursor = cursor.get(key)?;
    }
    match cursor {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().map(|f| f.max(0.0) as u64)),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// Normalize a `QueryResourceConsumption` payload. Fields the payload does
/// not carry stay `None`.
pub fn parse_resource_consumption(raw: &str) -> ServerStatistics {
    let mut stats = ServerStatistics {
        raw_json: raw.to_string(),
        ..ServerStatistics::default()
    };
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return stats;
    };
    stats.server_duration_ms = value.get("ExecutionTime").and_then(|v| match v {
        Value::Number(n) => n.as_f64().map(|seconds| seconds * 1000.0),
        Value::String(s) => timespan_ms(s),
        _ => None,
    });
    let usage = value.get("resource_usage");
    if let Some(usage) = usage {
        stats.total_cpu_ms = usage
            .get("cpu")
            .and_then(|cpu| cpu.get("total cpu"))
            .and_then(Value::as_str)
            .and_then(timespan_ms);
        stats.peak_memory_bytes = u64_at(usage, &["memory", "peak_per_node"]);
        stats.memory_cache_hits = u64_at(usage, &["cache", "memory", "hits"]);
        stats.memory_cache_misses = u64_at(usage, &["cache", "memory", "misses"]);
        stats.disk_cache_hits = u64_at(usage, &["cache", "disk", "hits"]);
        stats.disk_cache_misses = u64_at(usage, &["cache", "disk", "misses"]);
        stats.shards_hot_hit_bytes = u64_at(usage, &["cache", "shards", "hot", "hitbytes"]);
        stats.shards_hot_miss_bytes = u64_at(usage, &["cache", "shards", "hot", "missbytes"]);
        stats.shards_cold_hit_bytes = u64_at(usage, &["cache", "shards", "cold", "hitbytes"]);
        stats.shards_cold_miss_bytes = u64_at(usage, &["cache", "shards", "cold", "missbytes"]);
    }
    if let Some(input) = value.get("input_dataset_statistics") {
        stats.extents_scanned = u64_at(input, &["extents", "scanned"]);
        stats.extents_total = u64_at(input, &["extents", "total"]);
        stats.rows_scanned = u64_at(input, &["rows", "scanned"]);
        stats.rows_total = u64_at(input, &["rows", "total"]);
    }
    if let Some(tables) = value.get("dataset_statistics").and_then(Value::as_array) {
        let rows: Vec<u64> = tables
            .iter()
            .filter_map(|t| u64_at(t, &["table_row_count"]))
            .collect();
        let bytes: Vec<u64> = tables
            .iter()
            .filter_map(|t| u64_at(t, &["table_size"]))
            .collect();
        if !rows.is_empty() {
            stats.result_rows = Some(rows.iter().sum());
        }
        if !bytes.is_empty() {
            stats.result_bytes = Some(bytes.iter().sum());
        }
    }
    stats
}

/// What a `QueryCompletionInformation` table reported.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompletionInfo {
    /// The `QueryResourceConsumption` payload, when present.
    pub resource_consumption: Option<String>,
    /// Warning and error events (`LevelName` Warning / Error / Critical),
    /// as readable text.
    pub warnings: Vec<String>,
}

/// Read a `QueryCompletionInformation` table's rows.
pub fn parse_completion_information(columns: &[KustoColumn], rows: &[Value]) -> CompletionInfo {
    let index = |name: &str| columns.iter().position(|c| c.name == name);
    let (event, level, payload, status) = (
        index("EventTypeName"),
        index("LevelName"),
        index("Payload"),
        index("StatusCodeName"),
    );
    let text = |row: &[Value], i: Option<usize>| -> String {
        i.and_then(|i| row.get(i))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            })
            .unwrap_or_default()
    };
    let mut info = CompletionInfo::default();
    for row in rows.iter().filter_map(Value::as_array) {
        let event_name = text(row, event);
        let payload_text = text(row, payload);
        if event_name == "QueryResourceConsumption" {
            info.resource_consumption = Some(payload_text.clone());
            continue;
        }
        let level_name = text(row, level);
        if matches!(level_name.as_str(), "Warning" | "Error" | "Critical") {
            let detail = serde_json::from_str::<Value>(&payload_text)
                .ok()
                .and_then(|p| {
                    p.get("Text")
                        .or_else(|| p.get("Message"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| one_api_errors_text(&p))
                })
                .unwrap_or(payload_text);
            let status_name = text(row, status);
            let line = if status_name.is_empty() || detail.contains(&status_name) {
                format!("{level_name}: {detail}")
            } else {
                format!("{level_name}: {detail} ({status_name})")
            };
            info.warnings.push(line);
        }
    }
    info
}

/// Read the `@ExtendedProperties` (QueryProperties) table: the
/// visualization requested for each primary table id.
pub fn parse_visualizations(
    columns: &[KustoColumn],
    rows: &[Value],
) -> Vec<(i64, ResultVisualization)> {
    let index = |name: &str| columns.iter().position(|c| c.name == name);
    let (table_id, key, value) = (index("TableId"), index("Key"), index("Value"));
    let mut out = Vec::new();
    for row in rows.iter().filter_map(Value::as_array) {
        let key_text = key.and_then(|i| row.get(i)).and_then(Value::as_str);
        if key_text != Some("Visualization") {
            continue;
        }
        let id = table_id
            .and_then(|i| row.get(i))
            .and_then(Value::as_i64)
            .unwrap_or(-1);
        let Some(raw) = value.and_then(|i| row.get(i)) else {
            continue;
        };
        let (raw_json, parsed) = match raw {
            Value::String(s) => (s.clone(), serde_json::from_str::<Value>(s).ok()),
            other => (other.to_string(), Some(other.clone())),
        };
        let Some(parsed) = parsed else { continue };
        let Some(kind) = parsed
            .get("Visualization")
            .and_then(Value::as_str)
            .filter(|k| !k.is_empty())
        else {
            continue;
        };
        let string = |name: &str| {
            parsed
                .get(name)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let list = |name: &str| -> Vec<String> {
            match parsed.get(name) {
                Some(Value::String(s)) => s
                    .split(',')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect(),
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
                _ => Vec::new(),
            }
        };
        out.push((
            id,
            ResultVisualization {
                kind: kind.to_string(),
                title: string("Title"),
                x_column: string("XColumn"),
                y_columns: list("YColumns"),
                series: list("Series"),
                mode: string("Kind"),
                raw_json,
            },
        ));
    }
    out
}

/// One table of a v1 (management) response.
#[derive(Debug, Clone, PartialEq)]
pub struct V1Table {
    pub name: String,
    pub columns: Vec<KustoColumn>,
    pub rows: Vec<Vec<CellValue>>,
}

/// Parse a v1 response (`{"Tables":[{TableName, Columns, Rows}, …]}`).
/// Returns the tables, or the error the body carries.
pub fn parse_v1_response(body: &[u8]) -> Result<Vec<V1Table>, String> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|e| format!("the cluster sent a response SQLLY could not read: {e}"))?;
    if let Some(error) = value.get("error").and_then(error_object_text) {
        return Err(error);
    }
    let tables = value
        .get("Tables")
        .and_then(Value::as_array)
        .ok_or_else(|| "the cluster's response has no result tables".to_string())?;
    let mut out = Vec::new();
    for table in tables {
        let columns = table.get("Columns").map(parse_columns).unwrap_or_default();
        let mut rows = Vec::new();
        for row in table
            .get("Rows")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            match row {
                Value::Array(cells) => rows.push(row_cells(&columns, cells)),
                other => {
                    if let Some(error) = one_api_errors_text(other) {
                        return Err(error);
                    }
                }
            }
        }
        out.push(V1Table {
            name: table
                .get("TableName")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            columns,
            rows,
        });
    }
    Ok(out)
}

/// The primary tables of a v1 response. When the response carries a
/// `TableOfContents` (a query sent to the v1 endpoint), its `QueryResult`
/// entries pick the primary tables; a management command's tables are all
/// primary except the trailing table of contents itself.
pub fn v1_primary_tables(tables: Vec<V1Table>) -> Vec<V1Table> {
    let toc_index = tables.iter().rposition(|t| {
        t.columns.len() >= 4
            && t.columns.iter().any(|c| c.name == "Kind")
            && t.columns.iter().any(|c| c.name == "Name")
            && t.columns.iter().any(|c| c.name == "Id")
    });
    let Some(toc_index) = toc_index.filter(|i| *i + 1 == tables.len() && tables.len() > 1) else {
        return tables;
    };
    let toc = &tables[toc_index];
    let kind_col = toc.columns.iter().position(|c| c.name == "Kind");
    let ordinal_col = toc.columns.iter().position(|c| c.name == "Ordinal");
    let primary: Vec<usize> = toc
        .rows
        .iter()
        .filter(|row| {
            kind_col
                .and_then(|i| row.get(i))
                .is_some_and(|k| matches!(k, CellValue::String(s) if s == "QueryResult"))
        })
        .filter_map(|row| match ordinal_col.and_then(|i| row.get(i)) {
            Some(CellValue::I64(n)) => usize::try_from(*n).ok(),
            _ => None,
        })
        .collect();
    tables
        .into_iter()
        .enumerate()
        .filter(|(i, _)| primary.contains(i))
        .map(|(_, t)| t)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cells_keep_kusto_types_intact() {
        assert_eq!(cell("bool", &json!(true)), CellValue::Bool(true));
        assert_eq!(cell("bool", &json!(0)), CellValue::Bool(false));
        assert_eq!(
            cell("long", &json!(9_007_199_254_740_993_i64)),
            CellValue::I64(9_007_199_254_740_993)
        );
        assert_eq!(cell("int", &json!(-5)), CellValue::I64(-5));
        assert_eq!(cell("real", &json!(1.5)), CellValue::F64(1.5));
        assert_eq!(cell("real", &json!("NaN")), CellValue::String("NaN".into()));
        assert_eq!(
            cell("real", &json!("-Infinity")),
            CellValue::String("-Infinity".into())
        );
        assert_eq!(
            cell("decimal", &json!("12345678901234567890.123456789012")),
            CellValue::String("12345678901234567890.123456789012".into())
        );
        assert_eq!(
            cell("datetime", &json!("2024-02-29T23:59:59.1234567Z")),
            CellValue::String("2024-02-29T23:59:59.1234567Z".into())
        );
        assert_eq!(
            cell("timespan", &json!("1.02:03:04.5")),
            CellValue::String("1.02:03:04.5".into())
        );
        assert_eq!(
            cell("dynamic", &json!({"a": [1, null, "x"]})),
            CellValue::String(r#"{"a":[1,null,"x"]}"#.into())
        );
        assert_eq!(
            cell("dynamic", &json!("plain")),
            CellValue::String("plain".into())
        );
        assert_eq!(cell("string", &json!(null)), CellValue::Null);
        assert_eq!(cell("dynamic", &json!(null)), CellValue::Null);
    }

    #[test]
    fn timespans_parse_to_milliseconds() {
        assert_eq!(timespan_ms("00:00:00.0156250"), Some(15.625));
        assert_eq!(timespan_ms("1.00:00:01"), Some(86_401_000.0));
        assert_eq!(timespan_ms("-00:01:00"), Some(-60_000.0));
        assert_eq!(timespan_ms("garbage"), None);
    }

    #[test]
    fn clr_types_map_to_kusto_names() {
        assert_eq!(normalize_type(None, Some("System.Int64")), "long");
        assert_eq!(normalize_type(None, Some("Object")), "dynamic");
        assert_eq!(normalize_type(Some("Int64"), Some("Int64")), "long");
        assert_eq!(normalize_type(Some("timespan"), None), "timespan");
    }

    #[test]
    fn http_errors_read_the_detailed_message() {
        let body = r#"{"error":{"code":"BadRequest_SyntaxError","message":"Request is invalid and cannot be executed.","@message":"Syntax error: SYN0002: A recognition error occurred."}}"#;
        assert_eq!(
            http_error_text(400, body),
            "BadRequest_SyntaxError: Syntax error: SYN0002: A recognition error occurred."
        );
        assert_eq!(http_error_text(502, ""), "the cluster answered HTTP 502");
    }
}
