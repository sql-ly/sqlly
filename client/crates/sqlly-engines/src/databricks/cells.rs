//! Result values, exact.
//!
//! Integers that fit become [`CellValue::I64`]; decimals, dates, timestamps,
//! intervals, nested values and larger integers stay text, so nothing passes
//! through a float that did not start as one.
//!
//! How the API spells `NaN`, time zones and nested values inside Arrow is not
//! documented, so any shape this module does not expect is shown as Arrow
//! prints it rather than refused.

use std::fmt::Write as _;

use arrow::array::{Array, AsArray};
use arrow::datatypes::{
    DataType, Date32Type, Decimal128Type, Decimal256Type, Float32Type, Float64Type, Int8Type,
    Int16Type, Int32Type, Int64Type, TimeUnit, TimestampMicrosecondType, TimestampMillisecondType,
    TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use base64::Engine as _;
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use sqlly_core::{CellValue, ResultColumn};

use super::api::{Column, Malformed};

impl Column {
    pub fn to_result_column(&self) -> ResultColumn {
        ResultColumn {
            name: self.name.clone(),
            data_type: self.type_text.clone(),
            // The manifest does not say, so nothing may assume NOT NULL.
            nullable: true,
        }
    }
}

/// A cell of the `JSON_ARRAY` form, where every value is text.
pub fn text_cell(column: &Column, value: Option<&str>) -> CellValue {
    let Some(value) = value else {
        return CellValue::Null;
    };
    let as_is = || CellValue::String(value.to_string());
    match column.type_name.as_str() {
        "BOOLEAN" if value.eq_ignore_ascii_case("true") => CellValue::Bool(true),
        "BOOLEAN" if value.eq_ignore_ascii_case("false") => CellValue::Bool(false),
        "BYTE" | "SHORT" | "INT" | "LONG" => value.parse().map_or_else(|_| as_is(), CellValue::I64),
        "FLOAT" | "DOUBLE" => match value.parse::<f64>() {
            Ok(number) if number.is_finite() => CellValue::F64(number),
            _ => as_is(),
        },
        _ => as_is(),
    }
}

/// Row `row` of an Arrow column.
pub fn arrow_cell(array: &dyn Array, row: usize) -> Result<CellValue, Malformed> {
    if array.is_null(row) || array.data_type() == &DataType::Null {
        return Ok(CellValue::Null);
    }
    Ok(match array.data_type() {
        DataType::Boolean => CellValue::Bool(array.as_boolean().value(row)),
        DataType::Float32 => {
            float_cell(short_float(array.as_primitive::<Float32Type>().value(row)))
        }
        DataType::Float64 => float_cell(array.as_primitive::<Float64Type>().value(row)),
        DataType::Binary => CellValue::Bytes(array.as_binary::<i32>().value(row).to_vec()),
        DataType::LargeBinary => CellValue::Bytes(array.as_binary::<i64>().value(row).to_vec()),
        DataType::BinaryView => CellValue::Bytes(array.as_binary_view().value(row).to_vec()),
        DataType::FixedSizeBinary(_) => {
            CellValue::Bytes(array.as_fixed_size_binary().value(row).to_vec())
        }
        _ => match integer(array, row) {
            Some(Integer::Small(value)) => CellValue::I64(value),
            Some(Integer::Large(value)) => CellValue::String(value.to_string()),
            None => CellValue::String(scalar_or_json(array, row)?),
        },
    })
}

enum Integer {
    Small(i64),
    Large(u64),
}

fn integer(array: &dyn Array, row: usize) -> Option<Integer> {
    Some(Integer::Small(match array.data_type() {
        DataType::Int8 => array.as_primitive::<Int8Type>().value(row).into(),
        DataType::Int16 => array.as_primitive::<Int16Type>().value(row).into(),
        DataType::Int32 => array.as_primitive::<Int32Type>().value(row).into(),
        DataType::Int64 => array.as_primitive::<Int64Type>().value(row),
        DataType::UInt8 => array.as_primitive::<UInt8Type>().value(row).into(),
        DataType::UInt16 => array.as_primitive::<UInt16Type>().value(row).into(),
        DataType::UInt32 => array.as_primitive::<UInt32Type>().value(row).into(),
        DataType::UInt64 => {
            let value = array.as_primitive::<UInt64Type>().value(row);
            match i64::try_from(value) {
                Ok(value) => value,
                Err(_) => return Some(Integer::Large(value)),
            }
        }
        _ => return None,
    }))
}

/// The double whose shortest text is the float's: `0.1f32` shows as `0.1`,
/// not `0.10000000149011612`.
fn short_float(value: f32) -> f64 {
    value.to_string().parse().unwrap_or(f64::from(value))
}

fn float_cell(value: f64) -> CellValue {
    if value.is_finite() {
        CellValue::F64(value)
    } else {
        CellValue::String(float_word(value).to_string())
    }
}

fn float_word(value: f64) -> &'static str {
    if value.is_nan() {
        "NaN"
    } else if value > 0.0 {
        "Infinity"
    } else {
        "-Infinity"
    }
}

fn is_nested(kind: &DataType) -> bool {
    matches!(
        kind,
        DataType::Struct(_)
            | DataType::Map(_, _)
            | DataType::List(_)
            | DataType::LargeList(_)
            | DataType::FixedSizeList(_, _)
    )
}

fn scalar_or_json(array: &dyn Array, row: usize) -> Result<String, Malformed> {
    if is_nested(array.data_type()) {
        let mut out = String::new();
        write_json(array, row, &mut out)?;
        return Ok(out);
    }
    scalar_text(array, row)
}

/// The text of a value that is neither nested nor null.
fn scalar_text(array: &dyn Array, row: usize) -> Result<String, Malformed> {
    Ok(match array.data_type() {
        DataType::Utf8 => array.as_string::<i32>().value(row).to_string(),
        DataType::LargeUtf8 => array.as_string::<i64>().value(row).to_string(),
        DataType::Utf8View => array.as_string_view().value(row).to_string(),
        DataType::Decimal128(_, _) => array.as_primitive::<Decimal128Type>().value_as_string(row),
        DataType::Decimal256(_, _) => array.as_primitive::<Decimal256Type>().value_as_string(row),
        DataType::Date32 => date_text(array.as_primitive::<Date32Type>().value(row)),
        DataType::Timestamp(unit, zone) => timestamp_text(array, row, unit, zone.is_some()),
        _ => arrow::util::display::array_value_to_string(array, row)
            .map_err(|e| Malformed(format!("a result value cannot be read: {e}")))?,
    })
}

fn date_text(days: i32) -> String {
    let epoch = NaiveDate::default();
    match epoch.checked_add_signed(TimeDelta::days(days.into())) {
        Some(date) => date.to_string(),
        // Databricks dates reach further than the calendar library.
        None => format!("{days} days from 1970-01-01"),
    }
}

/// `TIMESTAMP` is an instant and is shown in UTC with its offset;
/// `TIMESTAMP_NTZ` has no zone and gets none.
fn timestamp_text(array: &dyn Array, row: usize, unit: &TimeUnit, has_zone: bool) -> String {
    let (raw, per_second) = match unit {
        TimeUnit::Second => (array.as_primitive::<TimestampSecondType>().value(row), 1),
        TimeUnit::Millisecond => (
            array.as_primitive::<TimestampMillisecondType>().value(row),
            1_000,
        ),
        TimeUnit::Microsecond => (
            array.as_primitive::<TimestampMicrosecondType>().value(row),
            1_000_000,
        ),
        TimeUnit::Nanosecond => (
            array.as_primitive::<TimestampNanosecondType>().value(row),
            1_000_000_000,
        ),
    };
    let nanos = raw.rem_euclid(per_second) * (1_000_000_000 / per_second);
    let instant: Option<DateTime<Utc>> =
        DateTime::from_timestamp(raw.div_euclid(per_second), nanos as u32);
    match instant {
        Some(instant) if has_zone => instant.format("%Y-%m-%d %H:%M:%S%.f+00:00").to_string(),
        Some(instant) => instant.format("%Y-%m-%d %H:%M:%S%.f").to_string(),
        None => format!("{raw}/{per_second} seconds from 1970-01-01"),
    }
}

/// Write a value as JSON text, keeping every digit of its numbers.
fn write_json(array: &dyn Array, row: usize, out: &mut String) -> Result<(), Malformed> {
    if array.is_null(row) || array.data_type() == &DataType::Null {
        out.push_str("null");
        return Ok(());
    }
    if let Some(value) = integer(array, row) {
        let _ = match value {
            Integer::Small(value) => write!(out, "{value}"),
            Integer::Large(value) => write!(out, "{value}"),
        };
        return Ok(());
    }
    match array.data_type() {
        DataType::Boolean => {
            let _ = write!(out, "{}", array.as_boolean().value(row));
        }
        DataType::Float32 => write_float(
            short_float(array.as_primitive::<Float32Type>().value(row)),
            out,
        ),
        DataType::Float64 => write_float(array.as_primitive::<Float64Type>().value(row), out),
        DataType::Decimal128(_, _) | DataType::Decimal256(_, _) => {
            out.push_str(&scalar_text(array, row)?);
        }
        DataType::Binary => write_bytes(array.as_binary::<i32>().value(row), out),
        DataType::LargeBinary => write_bytes(array.as_binary::<i64>().value(row), out),
        DataType::BinaryView => write_bytes(array.as_binary_view().value(row), out),
        DataType::FixedSizeBinary(_) => write_bytes(array.as_fixed_size_binary().value(row), out),
        DataType::List(_) => write_list(array.as_list::<i32>().value(row).as_ref(), out)?,
        DataType::LargeList(_) => write_list(array.as_list::<i64>().value(row).as_ref(), out)?,
        DataType::FixedSizeList(_, _) => {
            write_list(array.as_fixed_size_list().value(row).as_ref(), out)?;
        }
        DataType::Struct(_) => {
            let value = array.as_struct();
            out.push('{');
            for (at, field) in value.fields().iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                write_text(field.name(), out);
                out.push(':');
                write_json(value.column(at).as_ref(), row, out)?;
            }
            out.push('}');
        }
        DataType::Map(_, _) => {
            let entries = array.as_map().value(row);
            let (keys, values) = (entries.column(0), entries.column(1));
            out.push('{');
            for at in 0..entries.len() {
                if at > 0 {
                    out.push(',');
                }
                // JSON keys are strings whatever the map's key type is.
                let key = match integer(keys.as_ref(), at) {
                    Some(Integer::Small(key)) => key.to_string(),
                    Some(Integer::Large(key)) => key.to_string(),
                    None => scalar_or_json(keys.as_ref(), at)?,
                };
                write_text(&key, out);
                out.push(':');
                write_json(values.as_ref(), at, out)?;
            }
            out.push('}');
        }
        _ => write_text(&scalar_text(array, row)?, out),
    }
    Ok(())
}

fn write_list(items: &dyn Array, out: &mut String) -> Result<(), Malformed> {
    out.push('[');
    for at in 0..items.len() {
        if at > 0 {
            out.push(',');
        }
        write_json(items, at, out)?;
    }
    out.push(']');
    Ok(())
}

fn write_float(value: f64, out: &mut String) {
    if value.is_finite() {
        let _ = write!(out, "{value}");
    } else {
        write_text(float_word(value), out);
    }
}

fn write_bytes(value: &[u8], out: &mut String) {
    write_text(
        &base64::engine::general_purpose::STANDARD.encode(value),
        out,
    );
}

fn write_text(value: &str, out: &mut String) {
    out.push_str(&serde_json::Value::from(value).to_string());
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{
        ArrayRef, Date32Array, Decimal128Array, Float32Array, Float64Array, Int32Array, Int64Array,
        ListArray, StringArray, StructArray, TimestampMicrosecondArray, UInt64Array,
    };
    use arrow::datatypes::Field;

    use super::*;

    fn cell(array: impl Array) -> CellValue {
        arrow_cell(&array, 0).unwrap()
    }

    fn string(text: &str) -> CellValue {
        CellValue::String(text.to_string())
    }

    #[test]
    fn numbers_keep_every_digit() {
        assert_eq!(
            cell(Int64Array::from(vec![i64::MIN])),
            CellValue::I64(i64::MIN)
        );
        assert_eq!(
            cell(UInt64Array::from(vec![u64::MAX])),
            string("18446744073709551615")
        );
        let decimal = Decimal128Array::from(vec![-12_345_678_901_234_567_890_123_456_789i128])
            .with_precision_and_scale(38, 10)
            .unwrap();
        assert_eq!(cell(decimal), string("-1234567890123456789.0123456789"));
        assert_eq!(cell(Float32Array::from(vec![0.1f32])), CellValue::F64(0.1));
        assert_eq!(cell(Float64Array::from(vec![f64::NAN])), string("NaN"));
        assert_eq!(
            cell(Float64Array::from(vec![f64::NEG_INFINITY])),
            string("-Infinity")
        );
        assert_eq!(cell(Int32Array::from(vec![None])), CellValue::Null);
    }

    #[test]
    fn times_are_text_with_a_zone_only_when_they_have_one() {
        assert_eq!(cell(Date32Array::from(vec![-1])), string("1969-12-31"));
        assert_eq!(
            cell(Date32Array::from(vec![i32::MAX])),
            string("2147483647 days from 1970-01-01")
        );
        let before_epoch = TimestampMicrosecondArray::from(vec![-1]);
        assert_eq!(
            cell(before_epoch.clone()),
            string("1969-12-31 23:59:59.999999")
        );
        assert_eq!(
            cell(before_epoch.with_timezone("America/New_York")),
            string("1969-12-31 23:59:59.999999+00:00")
        );
        assert_eq!(
            cell(TimestampMicrosecondArray::from(vec![0])),
            string("1970-01-01 00:00:00")
        );
    }

    #[test]
    fn nested_values_become_json() {
        let fields = vec![
            (
                Arc::new(Field::new("id", DataType::Int64, true)),
                Arc::new(Int64Array::from(vec![i64::MAX])) as ArrayRef,
            ),
            (
                Arc::new(Field::new("a \"b\"", DataType::Utf8, true)),
                Arc::new(StringArray::from(vec!["x\ny"])) as ArrayRef,
            ),
        ];
        assert_eq!(
            cell(StructArray::from(fields)),
            string(r#"{"id":9223372036854775807,"a \"b\"":"x\ny"}"#)
        );
        let list = ListArray::from_iter_primitive::<Int32Type, _, _>(vec![Some(vec![
            Some(1),
            None,
            Some(3),
        ])]);
        assert_eq!(cell(list), string("[1,null,3]"));
    }

    #[test]
    fn json_cells_follow_the_declared_type() {
        let column = |type_name: &str| Column {
            type_name: type_name.into(),
            ..Column::default()
        };
        for (kind, value, expected) in [
            ("BOOLEAN", "true", CellValue::Bool(true)),
            ("LONG", "9223372036854775807", CellValue::I64(i64::MAX)),
            ("LONG", "9223372036854775808", string("9223372036854775808")),
            ("DOUBLE", "1.5E10", CellValue::F64(1.5e10)),
            ("DOUBLE", "NaN", string("NaN")),
            ("DECIMAL", "1.10", string("1.10")),
            ("BINARY", "AQI=", string("AQI=")),
            ("STRING", "1", string("1")),
        ] {
            assert_eq!(text_cell(&column(kind), Some(value)), expected, "{kind}");
        }
        assert_eq!(text_cell(&column("LONG"), None), CellValue::Null);
    }

    #[test]
    fn nested_fixed_size_binary_encodes_as_base64_json() {
        let fixed = arrow::array::FixedSizeBinaryArray::try_from_iter(
            vec![vec![0x01u8, 0x02, 0x03]].into_iter(),
        )
        .unwrap();
        let field = Arc::new(Field::new("raw", DataType::FixedSizeBinary(3), false));
        let wrapped = StructArray::from(vec![(field, Arc::new(fixed) as ArrayRef)]);
        assert_eq!(cell(wrapped), string(r#"{"raw":"AQID"}"#));
    }
}
