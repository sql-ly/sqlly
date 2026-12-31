//! Reading the two answers the Power BI REST API gives to a DAX query:
//! Arrow streams from `executeDaxQueries`, JSON from `executeQueries`.

use arrow::ipc::reader::StreamReader;
use serde_json::Value;
use sqlly_core::{CellValue, ResultColumn, StudioError, StudioResult};

use super::sink::{Sink, column_label};
use crate::databricks::cells::arrow_cell;

/// The result rows asked for at most, which is also the service's default.
pub(super) const ROW_LIMIT: u64 = 1_000_000;

fn unreadable(detail: impl std::fmt::Display) -> StudioError {
    StudioError::QueryExecution(format!("Power BI's reply could not be read: {detail}"))
}

fn arrow_type(kind: &arrow::datatypes::DataType) -> String {
    use arrow::datatypes::DataType as T;
    match kind {
        T::Utf8 | T::LargeUtf8 | T::Utf8View => "string".into(),
        T::Int8 | T::Int16 | T::Int32 | T::Int64 => "int64".into(),
        T::UInt8 | T::UInt16 | T::UInt32 | T::UInt64 => "int64".into(),
        T::Float16 | T::Float32 | T::Float64 => "double".into(),
        T::Boolean => "boolean".into(),
        T::Decimal32(..) | T::Decimal64(..) | T::Decimal128(..) | T::Decimal256(..) => {
            "decimal".into()
        }
        T::Timestamp(..) | T::Date32 | T::Date64 => "dateTime".into(),
        T::Binary | T::LargeBinary | T::BinaryView | T::FixedSizeBinary(_) => "binary".into(),
        T::Dictionary(_, value) => arrow_type(value),
        _ => "variant".into(),
    }
}

/// `executeQueries` writes no more rows past 15 MB, and does not document an
/// error for it. A little under, since the last row is not written.
pub(super) const JSON_LIMIT_BYTES: usize = 14_500_000;

/// Send every result set in `body` to `sink`: one Arrow stream after
/// another, any of which may be an error instead of rows. Returns the number
/// of rows.
pub(super) async fn read_arrow(body: &[u8], sink: &mut Sink<'_, '_>) -> StudioResult<u64> {
    let mut cursor = std::io::Cursor::new(body);
    let mut total = 0;
    while (cursor.position() as usize) < body.len() {
        let mut reader = StreamReader::try_new(&mut cursor, None).map_err(unreadable)?;
        let schema = reader.schema();
        let about = |key: &str| schema.metadata().get(key).cloned().unwrap_or_default();
        if about("IsError").eq_ignore_ascii_case("true") {
            return Err(arrow_error(
                &about("FaultString"),
                &about("FaultCode"),
                &mut reader,
            ));
        }
        sink.begin(
            schema
                .fields()
                .iter()
                .map(|f| ResultColumn {
                    name: column_label(f.name()),
                    data_type: arrow_type(f.data_type()),
                    nullable: f.is_nullable(),
                })
                .collect(),
        )
        .await?;
        let mut rows = 0;
        for batch in &mut reader {
            let batch = batch.map_err(unreadable)?;
            // Dictionary columns read as the values they stand for.
            let columns = batch
                .columns()
                .iter()
                .map(|column| match column.data_type() {
                    arrow::datatypes::DataType::Dictionary(_, value) => {
                        arrow::compute::cast(column, value)
                    }
                    _ => Ok(column.clone()),
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(unreadable)?;
            for row in 0..batch.num_rows() {
                let cells = columns
                    .iter()
                    .map(|column| arrow_cell(column.as_ref(), row))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| unreadable(e.0))?;
                rows += 1;
                if !sink.push(cells).await? {
                    return Ok(total + rows);
                }
            }
        }
        if !reader.is_finished() {
            return Err(unreadable("it ended before it was complete"));
        }
        if rows >= ROW_LIMIT {
            sink.message(format!(
                "This result stops at {ROW_LIMIT} rows, the most asked for in one query. Filter or aggregate to see the rest."
            ))?;
        }
        total += rows;
    }
    Ok(total)
}

/// The service's own words for a failed query, from the stream's metadata
/// and its rows.
fn arrow_error<R: std::io::Read>(
    fault: &str,
    code: &str,
    reader: &mut StreamReader<R>,
) -> StudioError {
    let mut lines: Vec<String> = Vec::new();
    for batch in reader.by_ref().flatten() {
        for row in 0..batch.num_rows() {
            let column = |name: &str| {
                let cell = arrow_cell(batch.column_by_name(name)?.as_ref(), row).ok()?;
                match cell {
                    CellValue::String(s) if !s.trim().is_empty() => Some(s),
                    _ => None,
                }
            };
            if let Some(text) = column("ErrorDescription").or_else(|| column("ErrorMessage"))
                && !lines.contains(&text)
            {
                lines.push(text);
            }
        }
    }
    if lines.is_empty() {
        lines.push(match (fault.is_empty(), code.is_empty()) {
            (false, _) => fault.to_string(),
            (true, false) => format!("the query failed ({code})"),
            (true, true) => "the query failed".to_string(),
        });
    }
    StudioError::QueryExecution(lines.join("\n"))
}

/// The deepest, most specific text of a JSON error object. The service nests
/// the useful part (`error.pbi.error.details[].detail.value`).
pub(super) fn json_error(error: &Value) -> Option<String> {
    fn details(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    match value.as_str() {
                        Some(text) if key == "value" && text.trim().contains(' ') => {
                            out.push(text.trim().to_string());
                        }
                        _ => details(value, out),
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|v| details(v, out)),
            _ => {}
        }
    }
    let error = error.get("error").unwrap_or(error);
    if !error.is_object() {
        return error.as_str().map(str::to_string);
    }
    let mut found = Vec::new();
    details(error, &mut found);
    found.dedup();
    if !found.is_empty() {
        return Some(found.join("\n"));
    }
    ["message", "code"]
        .iter()
        .filter_map(|key| error[*key].as_str())
        .find(|text| !text.trim().is_empty())
        .map(str::to_string)
}

/// Send the one table of a JSON answer to `sink`.
pub(super) async fn read_json(body: &[u8], sink: &mut Sink<'_, '_>) -> StudioResult<u64> {
    let answer: Value = serde_json::from_slice(body).map_err(unreadable)?;
    let result = &answer["results"][0];
    let mut total = 0;
    for table in result["tables"].as_array().into_iter().flatten() {
        let rows = table["rows"].as_array().map_or(&[][..], Vec::as_slice);
        // Every row repeats the names; a blank may be left out of one.
        let mut names: Vec<&String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for row in rows {
            for name in row.as_object().into_iter().flat_map(|o| o.keys()) {
                if seen.insert(name) {
                    names.push(name);
                }
            }
        }
        if names.is_empty() {
            sink.message(
                "The query returned no rows. Power BI leaves the column names out of an empty result on this connection."
                    .to_string(),
            )?;
        }
        sink.begin(
            names
                .iter()
                .map(|name| ResultColumn {
                    name: column_label(name),
                    data_type: json_type(rows, name).to_string(),
                    nullable: true,
                })
                .collect(),
        )
        .await?;
        for row in rows {
            let cells = names.iter().map(|name| json_cell(&row[*name])).collect();
            total += 1;
            if !sink.push(cells).await? {
                return Ok(total);
            }
        }
        if let Some(text) = table.get("error").and_then(json_error) {
            return Err(incomplete(text, total, sink)?);
        }
    }
    for holder in [result, &answer] {
        if let Some(text) = holder.get("error").and_then(json_error) {
            return Err(incomplete(text, total, sink)?);
        }
    }
    Ok(total)
}

/// A limit reached arrives as an error beside the rows that fitted.
fn incomplete(text: String, rows: u64, sink: &mut Sink<'_, '_>) -> StudioResult<StudioError> {
    if rows > 0 {
        sink.message(format!(
            "The result is incomplete: Power BI stopped after {rows} rows."
        ))?;
    }
    Ok(StudioError::QueryExecution(text))
}

fn json_cell(value: &Value) -> CellValue {
    match value {
        Value::Null => CellValue::Null,
        Value::Bool(b) => CellValue::Bool(*b),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(n), _) => CellValue::I64(n),
            (None, Some(f)) => CellValue::F64(f),
            _ => CellValue::String(n.to_string()),
        },
        Value::String(s) => CellValue::String(s.clone()),
        other => CellValue::String(other.to_string()),
    }
}

/// JSON says nothing about types, so a column's is what its values have in
/// common.
fn json_type(rows: &[Value], name: &str) -> &'static str {
    let mut found = None;
    for row in rows {
        let kind = match &row[name] {
            Value::Null => continue,
            Value::Bool(_) => "boolean",
            Value::Number(n) if n.is_f64() => "double",
            Value::Number(_) => "int64",
            Value::String(_) => "string",
            _ => "variant",
        };
        found = Some(match found {
            None => kind,
            Some(same) if same == kind => kind,
            Some("int64" | "double") if matches!(kind, "int64" | "double") => "double",
            Some(_) => return "variant",
        });
    }
    found.unwrap_or("variant")
}
