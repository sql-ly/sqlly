//! Vectors and other nested values in CSV cells.
//!
//! CSV has no nested types, so an export writes them as JSON text
//! (`[0.25,-1.0]`). This reads that text back into the reviewed column type,
//! and recognizes the columns that hold vectors.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::Arc;

use arrow::array::{AsArray, new_null_array};
use arrow::buffer::NullBuffer;
use arrow::datatypes::{Float16Type, Float32Type, Float64Type};
use arrow_array::types::ArrowPrimitiveType;
use arrow_array::{
    Array, ArrayRef, FixedSizeListArray, Float16Array, Float32Array, Float64Array, RecordBatch,
};
use arrow_schema::{DataType, Field, Fields, Schema, SchemaRef};
use serde_json::value::RawValue;

use super::import::RejectionReason;
use super::{arrow_error, invalid};
use crate::error::Result;

/// A cell that could not be read as its column's reviewed type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CellError {
    pub(super) column: String,
    pub(super) reason: RejectionReason,
    pub(super) message: String,
}

/// The first unreadable cell of each row, by row within a projected batch.
/// Those cells hold null in the batch.
pub(super) type CellErrors = BTreeMap<usize, CellError>;

/// Whether a CSV cell of this column type holds JSON text.
pub(super) fn is_nested(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::List(_)
            | DataType::LargeList(_)
            | DataType::FixedSizeList(_, _)
            | DataType::Struct(_)
            | DataType::Map(_, _)
    )
}

/// Finds the text columns of a CSV file that hold vectors: every cell is empty
/// or a number array, all of one length. Feed it every row of the file; a
/// column stays text unless all of its cells can be stored unchanged.
///
/// A column without a single value in the sample has no type yet, and would be
/// read as all null. If the file does have values for it, it becomes text.
pub(super) struct VectorDetector {
    candidates: Vec<VectorCandidate>,
    /// Columns without a type, and whether they turned out to have values.
    untyped: Vec<(usize, bool)>,
}

struct VectorCandidate {
    column: usize,
    dimension: Option<usize>,
    /// Arrays of whole numbers only are more likely IDs or counts.
    fractional: bool,
    /// Whether single precision keeps every number as written.
    fits_f32: bool,
}

impl VectorDetector {
    pub(super) fn new(schema: &Schema) -> Self {
        Self {
            candidates: schema
                .fields()
                .iter()
                .enumerate()
                .filter(|(_, field)| matches!(field.data_type(), DataType::Utf8 | DataType::Null))
                .map(|(column, _)| VectorCandidate {
                    column,
                    dimension: None,
                    fractional: false,
                    fits_f32: true,
                })
                .collect(),
            untyped: schema
                .fields()
                .iter()
                .enumerate()
                .filter(|(_, field)| field.data_type() == &DataType::Null)
                .map(|(column, _)| (column, false))
                .collect(),
        }
    }

    /// Whether more rows can still change what [`Self::apply`] returns.
    pub(super) fn is_undecided(&self) -> bool {
        !self.candidates.is_empty() || self.untyped.iter().any(|(_, has_values)| !has_values)
    }

    pub(super) fn observe(&mut self, batch: &RecordBatch) {
        for (column, has_values) in &mut self.untyped {
            *has_values = *has_values
                || batch
                    .columns()
                    .get(*column)
                    .and_then(|column| column.as_string_opt::<i32>())
                    .is_some_and(|cells| cells.iter().flatten().any(|cell| !cell.is_empty()));
        }
        self.candidates.retain_mut(|candidate| {
            let Some(cells) = batch.columns().get(candidate.column) else {
                return false;
            };
            // The sample of a column that has no type yet.
            if cells.data_type() == &DataType::Null {
                return true;
            }
            cells.as_string_opt::<i32>().is_some_and(|cells| {
                cells
                    .iter()
                    .flatten()
                    .filter(|cell| !cell.trim().is_empty())
                    .all(|cell| candidate.accept(cell))
            })
        });
    }

    /// `schema` with the vectors found so far as fixed-size lists, and the
    /// other columns that have values but no type as text.
    pub(super) fn apply(&self, schema: &SchemaRef) -> SchemaRef {
        let mut fields = schema.fields().iter().cloned().collect::<Vec<_>>();
        for (column, _) in self.untyped.iter().filter(|(_, has_values)| *has_values) {
            let field = fields[*column].as_ref().clone();
            fields[*column] = Arc::new(field.with_data_type(DataType::Utf8).with_nullable(true));
        }
        for candidate in self.candidates.iter().filter(|found| found.fractional) {
            let Some(dimension) = candidate
                .dimension
                .and_then(|length| i32::try_from(length).ok())
            else {
                continue;
            };
            let number = if candidate.fits_f32 {
                DataType::Float32
            } else {
                DataType::Float64
            };
            let item = Arc::new(Field::new("item", number, true));
            let field = fields[candidate.column]
                .as_ref()
                .clone()
                .with_data_type(DataType::FixedSizeList(item, dimension));
            fields[candidate.column] = Arc::new(field);
        }
        Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()))
    }
}

impl VectorCandidate {
    fn accept(&mut self, cell: &str) -> bool {
        let Ok(numbers) = parse_numbers(cell) else {
            return false;
        };
        // A vector with a gap cannot be searched, so it is not taken for one.
        if numbers.contains(&None) {
            return false;
        }
        // One number in brackets is more likely text than an embedding.
        if numbers.len() < 2 || self.dimension.is_some_and(|known| known != numbers.len()) {
            return false;
        }
        self.dimension = Some(numbers.len());
        for number in numbers.into_iter().flatten() {
            self.fractional |= number.contains(['.', 'e', 'E']);
            self.fits_f32 = self.fits_f32 && fits_f32(number);
        }
        true
    }
}

/// Whether single precision holds this number exactly, or prints it back with
/// the same value (`0.1` does, `16777217` does not).
fn fits_f32(number: &str) -> bool {
    let (Ok(exact), Ok(single)) = (number.parse::<f64>(), number.parse::<f32>()) else {
        return false;
    };
    single.is_finite()
        && (f64::from(single) == exact || single.to_string().parse::<f64>() == Ok(exact))
}

/// Reads a column of JSON text cells as `target`. An empty cell is null. A
/// cell that does not fit is null in the result and listed in `errors`.
pub(super) fn parse_cells(
    column: &str,
    cells: &ArrayRef,
    target: &DataType,
    errors: &mut CellErrors,
) -> Result<ArrayRef> {
    let text = arrow::compute::cast(cells, &DataType::Utf8)
        .map_err(arrow_error("read nested CSV column"))?;
    let text = text
        .as_string_opt::<i32>()
        .ok_or_else(|| invalid("source", "nested CSV column is not text"))?;
    let cells = text
        .iter()
        .map(|cell| cell.map(str::trim).filter(|cell| !cell.is_empty()))
        .collect::<Vec<_>>();
    match target {
        DataType::FixedSizeList(item, dimension) if item.data_type().is_floating() => {
            parse_vectors(column, &cells, item, *dimension, errors)
        }
        _ => parse_json(column, &cells, target, errors),
    }
}

fn record(errors: &mut CellErrors, row: usize, column: &str, failure: (RejectionReason, String)) {
    let (reason, message) = failure;
    errors.entry(row).or_insert_with(|| CellError {
        column: column.to_owned(),
        reason,
        message,
    });
}

/// Splits `[0.25, -1.0, null]` into its numbers. Each is kept as text, so it
/// is rounded once, straight to the column's own precision.
fn parse_numbers(cell: &str) -> std::result::Result<Vec<Option<&str>>, (RejectionReason, String)> {
    let not_numbers = || {
        (
            RejectionReason::InvalidValue,
            "expected a vector written as [0.1, 0.2, …]".to_owned(),
        )
    };
    let body = cell
        .trim()
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .ok_or_else(not_numbers)?;
    if body.trim().is_empty() {
        return Ok(Vec::new());
    }
    body.split(',')
        .enumerate()
        .map(|(index, number)| {
            let number = number.trim();
            if number == "null" {
                return Ok(None);
            }
            match number.parse::<f64>() {
                Ok(value) if value.is_finite() => Ok(Some(number)),
                Ok(_) => Err((
                    RejectionReason::NonFiniteVector,
                    format!("vector component {index} is not finite"),
                )),
                Err(_) => Err(not_numbers()),
            }
        })
        .collect()
}

fn parse_vectors(
    column: &str,
    cells: &[Option<&str>],
    item: &Arc<Field>,
    dimension: i32,
    errors: &mut CellErrors,
) -> Result<ArrayRef> {
    let length = usize::try_from(dimension)
        .map_err(|_| invalid("schema", "vector dimension must be positive"))?;
    let rows = cells
        .iter()
        .enumerate()
        .map(|(row, cell)| {
            let numbers = match parse_numbers((*cell)?) {
                Ok(numbers) => numbers,
                Err(failure) => {
                    record(errors, row, column, failure);
                    return None;
                }
            };
            let failure = if numbers.len() != length {
                (
                    RejectionReason::VectorDimension,
                    format!(
                        "vector dimension {} does not match reviewed dimension {dimension}",
                        numbers.len()
                    ),
                )
            } else if !item.is_nullable() && numbers.iter().any(Option::is_none) {
                (
                    RejectionReason::NullViolation,
                    "null is not allowed inside this vector".to_owned(),
                )
            } else {
                return Some(numbers);
            };
            record(errors, row, column, failure);
            None
        })
        .collect::<Vec<_>>();
    // A number beyond the item type's range becomes infinite here and is
    // rejected with the other non-finite components when rows are checked.
    // Null vectors hold zeros, so an item field that forbids nulls accepts them.
    let values: ArrayRef = match item.data_type() {
        DataType::Float64 => Arc::new(Float64Array::from(components(&rows, length, 0.0_f64))),
        DataType::Float32 => Arc::new(Float32Array::from(components(&rows, length, 0.0_f32))),
        // Through double precision: single precision would round it twice.
        _ => Arc::new(
            components(&rows, length, 0.0_f64)
                .into_iter()
                .map(|number| number.map(<Float16Type as ArrowPrimitiveType>::Native::from_f64))
                .collect::<Float16Array>(),
        ),
    };
    let nulls = NullBuffer::from(rows.iter().map(Option::is_some).collect::<Vec<_>>());
    Ok(Arc::new(
        FixedSizeListArray::try_new(item.clone(), dimension, values, Some(nulls))
            .map_err(arrow_error("construct vector column"))?,
    ))
}

fn components<T: std::str::FromStr + Copy>(
    rows: &[Option<Vec<Option<&str>>>],
    length: usize,
    hidden: T,
) -> Vec<Option<T>> {
    let mut values = Vec::with_capacity(rows.len() * length);
    for row in rows {
        match row {
            Some(numbers) => values.extend(
                numbers
                    .iter()
                    .map(|number| number.and_then(|number| number.parse().ok())),
            ),
            None => values.extend(std::iter::repeat_n(Some(hidden), length)),
        }
    }
    values
}

/// Reads lists, structs and maps through the JSON decoder. The whole column
/// is decoded at once; only if that fails is it decoded cell by cell to find
/// the rows at fault.
fn parse_json(
    column: &str,
    cells: &[Option<&str>],
    target: &DataType,
    errors: &mut CellErrors,
) -> Result<ArrayRef> {
    let schema = Arc::new(Schema::new(vec![Field::new("v", target.clone(), true)]));
    let checked = cells
        .iter()
        .enumerate()
        .map(|(row, cell)| {
            let cell = (*cell)?;
            let failure = match serde_json::from_str::<&RawValue>(cell) {
                Ok(value) => match check_json(value, target) {
                    Ok(()) => return Some(cell),
                    Err(message) => message,
                },
                Err(error) => format!("expected JSON text: {error}"),
            };
            record(
                errors,
                row,
                column,
                (RejectionReason::InvalidValue, failure),
            );
            None
        })
        .collect::<Vec<_>>();
    if let Ok(array) = decode_json(&schema, &checked) {
        return Ok(array);
    }
    let mut parts = Vec::with_capacity(checked.len());
    for (row, cell) in checked.iter().enumerate() {
        if cell.is_none() {
            parts.push(new_null_array(target, 1));
            continue;
        }
        match decode_json(&schema, std::slice::from_ref(cell)) {
            Ok(array) => parts.push(array),
            Err(error) => {
                record(
                    errors,
                    row,
                    column,
                    (RejectionReason::InvalidValue, error.to_string()),
                );
                parts.push(new_null_array(target, 1));
            }
        }
    }
    let parts = parts.iter().map(AsRef::as_ref).collect::<Vec<_>>();
    arrow::compute::concat(&parts).map_err(arrow_error("read nested CSV column"))
}

/// The members of a JSON object as written, repeated keys included.
struct Members<'a>(Vec<(String, &'a RawValue)>);

impl<'de: 'a, 'a> serde::Deserialize<'de> for Members<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Vec<(String, &'de RawValue)>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut members = Vec::new();
                while let Some(member) = map.next_entry()? {
                    members.push(member);
                }
                Ok(members)
            }
        }
        deserializer.deserialize_map(Visitor).map(Self)
    }
}

/// Refuses what the JSON decoder would change without saying so: it cuts
/// `1.9` to 1 for a whole number, drops the decimals a decimal type has no
/// room for, and keeps only the last of two equal struct keys. Anything else
/// that does not fit is left for the decoder to refuse.
fn check_json(value: &RawValue, target: &DataType) -> std::result::Result<(), String> {
    let text = value.get();
    if text == "null" {
        return Ok(());
    }
    match target {
        DataType::List(item) | DataType::LargeList(item) | DataType::FixedSizeList(item, _) => {
            let items = serde_json::from_str::<Vec<&RawValue>>(text).unwrap_or_default();
            items
                .into_iter()
                .try_for_each(|value| check_json(value, item.data_type()))
        }
        DataType::Struct(fields) => check_struct(text, fields),
        DataType::Map(entries, _) => {
            let DataType::Struct(entry) = entries.data_type() else {
                return Ok(());
            };
            let Some(kind) = entry.get(1).map(|field| field.data_type()) else {
                return Ok(());
            };
            let members = serde_json::from_str::<Members>(text).map_or(Vec::new(), |all| all.0);
            members
                .into_iter()
                .try_for_each(|(_, value)| check_json(value, kind))
        }
        _ => check_number(text, target),
    }
}

fn check_struct(text: &str, fields: &Fields) -> std::result::Result<(), String> {
    let members = serde_json::from_str::<Members>(text).map_or(Vec::new(), |all| all.0);
    let mut seen = std::collections::HashSet::new();
    for (key, value) in &members {
        if !seen.insert(key.as_str()) {
            return Err(format!("the key `{key}` appears twice"));
        }
        if let Some((_, field)) = fields.find(key) {
            check_json(value, field.data_type())?;
        }
    }
    Ok(())
}

fn check_number(text: &str, target: &DataType) -> std::result::Result<(), String> {
    // Numbers may also come as strings.
    let number = text.trim_matches('"');
    let Some((digits, exponent)) = decimal_parts(number) else {
        return Ok(());
    };
    match target {
        DataType::Decimal32(_, scale)
        | DataType::Decimal64(_, scale)
        | DataType::Decimal128(_, scale)
        | DataType::Decimal256(_, scale)
            if exponent < -i64::from(*scale) =>
        {
            Err(format!("{number} has more decimal places than {target}"))
        }
        kind if kind.is_integer() || kind.is_temporal() => {
            if exponent < 0 {
                return Err(format!("{number} is not a whole number"));
            }
            // `1e3` and `5.0` are read through double precision, which holds
            // 15 digits for certain.
            if number.contains(['.', 'e', 'E']) && digits + exponent > 15 {
                return Err(format!("{number} is too long to be read exactly"));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// How many digits a number has without outer zeros, and the power of ten of
/// the last one: `-12.50` is 125 × 10⁻¹, so (3, -1). `None` if it is not a
/// plain number.
fn decimal_parts(number: &str) -> Option<(i64, i64)> {
    let (mantissa, exponent) = match number.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (number, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!(
        "{}{fraction}",
        whole.strip_prefix(['-', '+']).unwrap_or(whole)
    );
    if digits.is_empty() || !digits.bytes().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    let significant = digits.trim_end_matches('0');
    let count = |text: &str| i64::try_from(text.len()).ok();
    if significant.is_empty() {
        return Some((0, 0));
    }
    let zeros = count(&digits)? - count(significant)?;
    Some((
        count(significant.trim_start_matches('0'))?,
        i64::from(exponent) - count(fraction)? + zeros,
    ))
}

fn decode_json(schema: &SchemaRef, cells: &[Option<&str>]) -> Result<ArrayRef> {
    if cells.is_empty() {
        return Ok(new_null_array(schema.field(0).data_type(), 0));
    }
    let mut lines = String::new();
    for cell in cells {
        lines.push_str("{\"v\":");
        lines.push_str(cell.unwrap_or("null"));
        lines.push_str("}\n");
    }
    let mut reader = arrow_json::ReaderBuilder::new(schema.clone())
        .with_batch_size(cells.len())
        // An unknown struct key is an error, not a silently dropped value.
        .with_strict_mode(true)
        .build(Cursor::new(lines))
        .map_err(arrow_error("read nested CSV column"))?;
    let batch = reader
        .next()
        .transpose()
        .map_err(arrow_error("read nested CSV column"))?
        .filter(|batch| batch.num_rows() == cells.len())
        .ok_or_else(|| invalid("source", "nested CSV column has an unexpected row count"))?;
    let array = batch.column(0);
    if !is_finite(array.as_ref()) {
        return Err(invalid("source", "a number is too large for its type"));
    }
    Ok(array.clone())
}

/// JSON has no infinity, so one means the number did not fit its type.
fn is_finite(array: &dyn Array) -> bool {
    match array.data_type() {
        DataType::Float16 => array
            .as_primitive::<Float16Type>()
            .iter()
            .flatten()
            .all(|value| value.is_finite()),
        DataType::Float32 => array
            .as_primitive::<Float32Type>()
            .iter()
            .flatten()
            .all(f32::is_finite),
        DataType::Float64 => array
            .as_primitive::<Float64Type>()
            .iter()
            .flatten()
            .all(f64::is_finite),
        DataType::List(_) => is_finite(array.as_list::<i32>().values().as_ref()),
        DataType::LargeList(_) => is_finite(array.as_list::<i64>().values().as_ref()),
        DataType::FixedSizeList(_, _) => is_finite(array.as_fixed_size_list().values().as_ref()),
        DataType::Struct(_) => array
            .as_struct()
            .columns()
            .iter()
            .all(|column| is_finite(column.as_ref())),
        DataType::Map(_, _) => is_finite(array.as_map().entries()),
        _ => true,
    }
}
