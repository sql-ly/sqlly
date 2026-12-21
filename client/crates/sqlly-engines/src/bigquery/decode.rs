//! BigQuery result rows as [`CellValue`]s.
//!
//! Rows arrive as `{"f":[{"v": …}, …]}`, positional against the schema, with
//! every scalar a JSON string. Only INT64, finite FLOAT64, BOOL and BYTES
//! become typed cells; every other scalar keeps the server's text, so no
//! digit of a decimal or timestamp is lost. Structs and arrays become JSON
//! text. Names inside a struct may be empty or repeated, so cells are always
//! matched by position, and a shape that does not match the schema is an
//! error rather than shifted values.

use std::fmt::Write as _;

use base64::Engine as _;
use serde::Deserialize;
use serde_json::Value;
use sqlly_core::{CellValue, ResultColumn};

/// The largest integer a JSON reader that uses doubles still reads exactly.
const MAX_SAFE_JSON_INTEGER: u64 = 1 << 53;

/// Deepest struct nesting decoded; the service's own limit is 15.
const MAX_DEPTH: usize = 64;

/// A column or struct field, from a result schema or a table's metadata.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Field {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub mode: Option<String>,
    pub fields: Vec<Field>,
    pub description: Option<String>,
    pub precision: Option<String>,
    pub scale: Option<String>,
    pub max_length: Option<String>,
    pub collation: Option<String>,
    pub default_value_expression: Option<String>,
    pub range_element_type: Option<RangeElement>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct RangeElement {
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("BigQuery sent a result SQLLY cannot read: {0}")]
pub struct DecodeError(pub String);

/// GoogleSQL's name for a type; the API still uses the legacy ones.
fn standard_name(kind: &str) -> String {
    match kind.to_ascii_uppercase().as_str() {
        "INTEGER" => "INT64".to_string(),
        "FLOAT" => "FLOAT64".to_string(),
        "BOOLEAN" => "BOOL".to_string(),
        "RECORD" => "STRUCT".to_string(),
        other => other.to_string(),
    }
}

impl Field {
    pub fn is_repeated(&self) -> bool {
        self.mode
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("REPEATED"))
    }

    pub fn is_nullable(&self) -> bool {
        !self
            .mode
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("REQUIRED"))
    }

    /// The type as GoogleSQL writes it: `NUMERIC(10, 2)`,
    /// `ARRAY<STRUCT<city STRING>>`.
    pub fn type_name(&self) -> String {
        let element = self.element_type_name();
        if self.is_repeated() {
            format!("ARRAY<{element}>")
        } else {
            element
        }
    }

    fn element_type_name(&self) -> String {
        let name = standard_name(&self.kind);
        match name.as_str() {
            "STRUCT" => {
                let fields: Vec<String> = self
                    .fields
                    .iter()
                    .map(|f| format!("{} {}", f.name, f.type_name()).trim().to_string())
                    .collect();
                format!("STRUCT<{}>", fields.join(", "))
            }
            "RANGE" => match &self.range_element_type {
                Some(element) => format!("RANGE<{}>", standard_name(&element.kind)),
                None => name,
            },
            "NUMERIC" | "BIGNUMERIC" => match (&self.precision, &self.scale) {
                (Some(p), Some(s)) => format!("{name}({p}, {s})"),
                (Some(p), None) => format!("{name}({p})"),
                _ => name,
            },
            "STRING" | "BYTES" => match &self.max_length {
                Some(length) => format!("{name}({length})"),
                None => name,
            },
            _ => name,
        }
    }

    pub fn to_result_column(&self) -> ResultColumn {
        ResultColumn {
            name: self.name.clone(),
            data_type: self.type_name(),
            nullable: self.is_nullable(),
        }
    }
}

/// The fields of a `TableSchema` object; a missing one has none.
pub fn schema_fields(schema: &Value) -> Result<Vec<Field>, DecodeError> {
    match schema.get("fields") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(fields) => serde_json::from_value(fields.clone())
            .map_err(|e| DecodeError(format!("the schema is malformed ({e})"))),
    }
}

/// Decode one `{"f":[…]}` row.
pub fn decode_row(fields: &[Field], row: &Value) -> Result<Vec<CellValue>, DecodeError> {
    cells(fields, row)?
        .iter()
        .zip(fields)
        .map(|(cell, field)| decode_cell(field, value_of(cell)?))
        .collect()
}

fn cells<'a>(fields: &[Field], row: &'a Value) -> Result<&'a [Value], DecodeError> {
    let cells = row
        .get("f")
        .and_then(Value::as_array)
        .ok_or_else(|| DecodeError("a row has no cells".to_string()))?;
    if cells.len() != fields.len() {
        return Err(DecodeError(format!(
            "a row has {} values for {} columns",
            cells.len(),
            fields.len()
        )));
    }
    Ok(cells)
}

fn value_of(cell: &Value) -> Result<&Value, DecodeError> {
    cell.get("v")
        .ok_or_else(|| DecodeError("a cell has no value".to_string()))
}

/// Text of a scalar. The service sends strings; a bare number or boolean is
/// taken as its JSON spelling.
fn scalar_text(value: &Value, field: &Field) -> Result<String, DecodeError> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Number(_) | Value::Bool(_) => Ok(value.to_string()),
        _ => Err(DecodeError(format!(
            "column {} holds a nested value where {} was declared",
            field.name,
            field.element_type_name()
        ))),
    }
}

fn decode_cell(field: &Field, value: &Value) -> Result<CellValue, DecodeError> {
    if value.is_null() {
        return Ok(CellValue::Null);
    }
    let kind = standard_name(&field.kind);
    if field.is_repeated() || kind == "STRUCT" {
        let mut out = String::new();
        write_json(field, value, &mut out, 0)?;
        return Ok(CellValue::String(out));
    }
    let text = scalar_text(value, field)?;
    Ok(match kind.as_str() {
        "INT64" => match text.parse::<i64>() {
            Ok(number) => CellValue::I64(number),
            Err(_) => CellValue::String(text),
        },
        "FLOAT64" => match text.parse::<f64>() {
            Ok(number) if number.is_finite() => CellValue::F64(number),
            _ => CellValue::String(text),
        },
        "BOOL" => match parse_bool(&text) {
            Some(value) => CellValue::Bool(value),
            None => CellValue::String(text),
        },
        "BYTES" => match base64::engine::general_purpose::STANDARD.decode(&text) {
            Ok(bytes) => CellValue::Bytes(bytes),
            Err(_) => CellValue::String(text),
        },
        "TIMESTAMP" => CellValue::String(timestamp_text(&text)),
        _ => CellValue::String(text),
    })
}

fn parse_bool(text: &str) -> Option<bool> {
    if text.eq_ignore_ascii_case("true") {
        Some(true)
    } else if text.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

/// `2024-05-01T12:30:00.123456000000Z` without its meaningless zeros. An
/// integer is the `INT64` output format, microseconds since 1970. Anything
/// else is shown as sent.
fn timestamp_text(text: &str) -> String {
    if let Ok(micros) = text.parse::<i64>() {
        return chrono::DateTime::from_timestamp_micros(micros).map_or_else(
            || text.to_string(),
            |at| trim_fraction(&at.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()),
        );
    }
    trim_fraction(text)
}

fn trim_fraction(text: &str) -> String {
    let Some(body) = text.strip_suffix('Z') else {
        return text.to_string();
    };
    match body.split_once('.') {
        Some((seconds, fraction)) if fraction.bytes().all(|b| b.is_ascii_digit()) => {
            let fraction = fraction.trim_end_matches('0');
            if fraction.is_empty() {
                format!("{seconds}Z")
            } else {
                format!("{seconds}.{fraction}Z")
            }
        }
        _ => text.to_string(),
    }
}

fn write_json(
    field: &Field,
    value: &Value,
    out: &mut String,
    depth: usize,
) -> Result<(), DecodeError> {
    if depth > MAX_DEPTH {
        return Err(DecodeError("a value is nested too deeply".to_string()));
    }
    if field.is_repeated() {
        if value.is_null() {
            out.push_str("null");
            return Ok(());
        }
        let items = value
            .as_array()
            .ok_or_else(|| DecodeError(format!("column {} is not an array", field.name)))?;
        let element = Field {
            mode: None,
            ..field.clone()
        };
        out.push('[');
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_json(&element, value_of(item)?, out, depth + 1)?;
        }
        out.push(']');
        return Ok(());
    }
    if value.is_null() {
        out.push_str("null");
        return Ok(());
    }
    let kind = standard_name(&field.kind);
    if kind == "STRUCT" {
        let cells = cells(&field.fields, value)?;
        let names = unique_names(&field.fields);
        out.push('{');
        for (i, (cell, inner)) in cells.iter().zip(&field.fields).enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_quoted(&names[i], out);
            out.push(':');
            write_json(inner, value_of(cell)?, out, depth + 1)?;
        }
        out.push('}');
        return Ok(());
    }
    let text = scalar_text(value, field)?;
    let bare = match kind.as_str() {
        "INT64" => text
            .parse::<i64>()
            .is_ok_and(|n| n.unsigned_abs() <= MAX_SAFE_JSON_INTEGER),
        "FLOAT64" | "JSON" => serde_json::from_str::<serde::de::IgnoredAny>(&text).is_ok(),
        "BOOL" => matches!(text.as_str(), "true" | "false"),
        _ => false,
    };
    if bare {
        out.push_str(&text);
    } else if kind == "TIMESTAMP" {
        push_quoted(&timestamp_text(&text), out);
    } else {
        push_quoted(&text, out);
    }
    Ok(())
}

fn push_quoted(text: &str, out: &mut String) {
    let _ = write!(out, "{}", Value::String(text.to_string()));
}

/// JSON keys for a struct's fields. A repeated key would make a JSON reader
/// drop a value, so unnamed and repeated fields get their position.
fn unique_names(fields: &[Field]) -> Vec<String> {
    let mut names: Vec<String> = Vec::with_capacity(fields.len());
    for (i, field) in fields.iter().enumerate() {
        let mut name = if field.name.is_empty() {
            format!("_field_{}", i + 1)
        } else {
            field.name.clone()
        };
        while names.contains(&name) {
            name = format!("{name}_{}", i + 1);
        }
        names.push(name);
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn field(kind: &str) -> Field {
        Field {
            name: "c".into(),
            kind: kind.into(),
            ..Field::default()
        }
    }

    fn one(field: Field, v: Value) -> CellValue {
        decode_row(&[field], &json!({ "f": [{ "v": v }] }))
            .unwrap()
            .remove(0)
    }

    fn text(value: &str) -> CellValue {
        CellValue::String(value.into())
    }

    #[test]
    fn scalars_keep_every_digit() {
        assert_eq!(
            one(field("INTEGER"), json!("9223372036854775807")),
            CellValue::I64(i64::MAX)
        );
        assert_eq!(
            one(field("INT64"), json!("9223372036854775808")),
            text("9223372036854775808")
        );
        let big = "0.12345678901234567890123456789012345678";
        assert_eq!(one(field("BIGNUMERIC"), json!(big)), text(big));
        assert_eq!(one(field("FLOAT"), json!("3.25")), CellValue::F64(3.25));
        for odd in ["NaN", "Infinity", "-Infinity", "-inf"] {
            assert_eq!(one(field("FLOAT64"), json!(odd)), text(odd));
        }
        assert_eq!(one(field("BOOLEAN"), json!("true")), CellValue::Bool(true));
        assert_eq!(
            one(field("BYTES"), json!("AP8=")),
            CellValue::Bytes(vec![0, 255])
        );
        assert_eq!(one(field("BYTES"), json!("??")), text("??"));
        assert_eq!(one(field("STRING"), json!("")), text(""));
        assert_eq!(one(field("STRING"), Value::Null), CellValue::Null);
        assert_eq!(one(field("SOMETHING_NEW"), json!("raw")), text("raw"));
    }

    #[test]
    fn timestamps_are_exact_in_either_documented_form() {
        for (wire, shown) in [
            (
                "2024-05-01T12:30:00.123456000000Z",
                "2024-05-01T12:30:00.123456Z",
            ),
            (
                "2024-05-01T12:30:00.123456789012Z",
                "2024-05-01T12:30:00.123456789012Z",
            ),
            ("2024-05-01T12:30:00.000000000000Z", "2024-05-01T12:30:00Z"),
            ("1714566600123456", "2024-05-01T12:30:00.123456Z"),
            ("1.714566600123456E9", "1.714566600123456E9"),
        ] {
            assert_eq!(one(field("TIMESTAMP"), json!(wire)), text(shown));
        }
    }

    #[test]
    fn nested_values_stay_in_place_when_some_are_null() {
        let record = Field {
            fields: vec![
                Field {
                    name: "a".into(),
                    kind: "STRING".into(),
                    ..Field::default()
                },
                Field {
                    name: "b".into(),
                    kind: "INTEGER".into(),
                    ..Field::default()
                },
                Field {
                    name: String::new(),
                    kind: "INTEGER".into(),
                    ..Field::default()
                },
                Field {
                    name: "a".into(),
                    kind: "JSON".into(),
                    ..Field::default()
                },
            ],
            mode: Some("REPEATED".into()),
            ..field("RECORD")
        };
        assert_eq!(
            record.type_name(),
            "ARRAY<STRUCT<a STRING, b INT64, INT64, a JSON>>"
        );
        let wire = json!([{ "v": { "f": [
            { "v": null },
            { "v": "9007199254740993" },
            { "v": "2" },
            { "v": "{\"n\":12345678901234567890.5}" }
        ] } }]);
        assert_eq!(
            one(record, wire),
            text(
                r#"[{"a":null,"b":"9007199254740993","_field_3":2,"a_4":{"n":12345678901234567890.5}}]"#
            )
        );
    }

    #[test]
    fn type_names_carry_their_parameters() {
        let mut numeric = field("NUMERIC");
        numeric.precision = Some("10".into());
        numeric.scale = Some("2".into());
        assert_eq!(numeric.type_name(), "NUMERIC(10, 2)");
        let mut range = field("RANGE");
        range.range_element_type = Some(RangeElement {
            kind: "DATE".into(),
        });
        assert_eq!(range.type_name(), "RANGE<DATE>");
    }

    #[test]
    fn a_row_that_does_not_fit_the_schema_is_an_error() {
        let fields = [field("STRING"), field("STRING")];
        for row in [
            json!({ "f": [{ "v": "a" }] }),
            json!({ "f": [{ "v": "a" }, {}] }),
            json!({ "f": [{ "v": "a" }, { "v": { "f": [] } }] }),
            json!({ "x": 1 }),
            json!(null),
        ] {
            assert!(decode_row(&fields, &row).is_err(), "{row}");
        }
        let array = Field {
            mode: Some("REPEATED".into()),
            ..field("STRING")
        };
        assert!(decode_row(&[array], &json!({ "f": [{ "v": "a" }] })).is_err());
        assert!(schema_fields(&json!({ "fields": 3 })).is_err());
    }
}
