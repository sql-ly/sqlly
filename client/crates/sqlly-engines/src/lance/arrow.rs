use std::fmt::Write as _;

use arrow::array::{
    Array, AsArray, BinaryArray, BinaryViewArray, BooleanArray, FixedSizeBinaryArray,
    FixedSizeListArray, Float16Array, Float32Array, Float64Array, GenericListArray, Int8Array,
    Int16Array, Int32Array, Int64Array, LargeBinaryArray, LargeStringArray, RecordBatch,
    StringArray, StringViewArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow::datatypes::{DataType, Field};
use arrow::util::display::{ArrayFormatter, FormatOptions};
use sqlly_core::{CellValue, ResultColumn};

const VECTOR_PREVIEW_COMPONENTS: usize = 4;

pub fn result_column(field: &Field) -> ResultColumn {
    ResultColumn {
        name: field.name().clone(),
        data_type: field.data_type().to_string(),
        nullable: field.is_nullable(),
    }
}

/// Pre-downcasts every column of a [`RecordBatch`] once so hot-path streaming
/// converts rows without per-cell downcasts or per-cell [`ArrayFormatter`]
/// allocations.
pub struct BatchRowConverter<'a> {
    columns: Vec<ColumnConverter<'a>>,
}

impl<'a> BatchRowConverter<'a> {
    pub fn new(batch: &'a RecordBatch) -> Self {
        let columns = batch
            .columns()
            .iter()
            .map(|column| ColumnConverter::new(column.as_ref()))
            .collect();
        Self { columns }
    }

    pub fn num_columns(&self) -> usize {
        self.columns.len()
    }

    pub fn cell(&self, column: usize, row: usize) -> CellValue {
        self.columns[column].cell(row)
    }

    pub fn row(&self, row: usize) -> Vec<CellValue> {
        let mut cells = Vec::with_capacity(self.columns.len());
        self.row_into(row, &mut cells);
        cells
    }

    pub fn row_into(&self, row: usize, out: &mut Vec<CellValue>) {
        out.clear();
        if out.capacity() < self.columns.len() {
            out.reserve(self.columns.len() - out.capacity());
        }
        for column in &self.columns {
            out.push(column.cell(row));
        }
    }
}

#[derive(Clone, Copy)]
enum FloatVectorChild<'a> {
    Float16(&'a Float16Array),
    Float32(&'a Float32Array),
    Float64(&'a Float64Array),
}

fn float_vector_child(array: &dyn Array) -> Option<FloatVectorChild<'_>> {
    match array.data_type() {
        DataType::Float16 => Some(FloatVectorChild::Float16(array.as_primitive())),
        DataType::Float32 => Some(FloatVectorChild::Float32(array.as_primitive())),
        DataType::Float64 => Some(FloatVectorChild::Float64(array.as_primitive())),
        _ => None,
    }
}

enum ColumnConverter<'a> {
    Null,
    Boolean(&'a BooleanArray),
    Int8(&'a Int8Array),
    Int16(&'a Int16Array),
    Int32(&'a Int32Array),
    Int64(&'a Int64Array),
    UInt8(&'a UInt8Array),
    UInt16(&'a UInt16Array),
    UInt32(&'a UInt32Array),
    UInt64(&'a UInt64Array),
    Float16(&'a Float16Array),
    Float32(&'a Float32Array),
    Float64(&'a Float64Array),
    Utf8(&'a StringArray),
    LargeUtf8(&'a LargeStringArray),
    Utf8View(&'a StringViewArray),
    Binary(&'a BinaryArray),
    LargeBinary(&'a LargeBinaryArray),
    BinaryView(&'a BinaryViewArray),
    FixedSizeBinary(&'a FixedSizeBinaryArray),
    FixedSizeFloatVector {
        list: &'a FixedSizeListArray,
        child: FloatVectorChild<'a>,
    },
    ListFloatVector {
        list: &'a GenericListArray<i32>,
        child: FloatVectorChild<'a>,
    },
    LargeListFloatVector {
        list: &'a GenericListArray<i64>,
        child: FloatVectorChild<'a>,
    },
    Formatted {
        array: &'a dyn Array,
        formatter: ArrayFormatter<'a>,
    },
    Unsupported {
        array: &'a dyn Array,
        message: String,
    },
}

impl<'a> ColumnConverter<'a> {
    fn new(array: &'a dyn Array) -> Self {
        match array.data_type() {
            DataType::Null => Self::Null,
            DataType::Boolean => Self::Boolean(array.as_boolean()),
            DataType::Int8 => Self::Int8(array.as_primitive()),
            DataType::Int16 => Self::Int16(array.as_primitive()),
            DataType::Int32 => Self::Int32(array.as_primitive()),
            DataType::Int64 => Self::Int64(array.as_primitive()),
            DataType::UInt8 => Self::UInt8(array.as_primitive()),
            DataType::UInt16 => Self::UInt16(array.as_primitive()),
            DataType::UInt32 => Self::UInt32(array.as_primitive()),
            DataType::UInt64 => Self::UInt64(array.as_primitive()),
            DataType::Float16 => Self::Float16(array.as_primitive()),
            DataType::Float32 => Self::Float32(array.as_primitive()),
            DataType::Float64 => Self::Float64(array.as_primitive()),
            DataType::Utf8 => Self::Utf8(array.as_string()),
            DataType::LargeUtf8 => Self::LargeUtf8(array.as_string()),
            DataType::Utf8View => Self::Utf8View(array.as_string_view()),
            DataType::Binary => Self::Binary(array.as_binary()),
            DataType::LargeBinary => Self::LargeBinary(array.as_binary()),
            DataType::BinaryView => Self::BinaryView(array.as_binary_view()),
            DataType::FixedSizeBinary(_) => Self::FixedSizeBinary(array.as_fixed_size_binary()),
            DataType::FixedSizeList(_, _) => {
                let list = array.as_fixed_size_list();
                if let Some(child) = float_vector_child(list.values().as_ref()) {
                    Self::FixedSizeFloatVector { list, child }
                } else {
                    Self::formatted(array)
                }
            }
            DataType::List(_) => {
                let list = array.as_list::<i32>();
                if let Some(child) = float_vector_child(list.values().as_ref()) {
                    Self::ListFloatVector { list, child }
                } else {
                    Self::formatted(array)
                }
            }
            DataType::LargeList(_) => {
                let list = array.as_list::<i64>();
                if let Some(child) = float_vector_child(list.values().as_ref()) {
                    Self::LargeListFloatVector { list, child }
                } else {
                    Self::formatted(array)
                }
            }
            _ => Self::formatted(array),
        }
    }

    fn formatted(array: &'a dyn Array) -> Self {
        let options = FormatOptions::new().with_null("NULL");
        match ArrayFormatter::try_new(array, &options) {
            Ok(formatter) => Self::Formatted { array, formatter },
            Err(error) => Self::Unsupported {
                array,
                message: format!("<unsupported Arrow value: {error}>"),
            },
        }
    }

    fn cell(&self, row: usize) -> CellValue {
        match self {
            Self::Null => CellValue::Null,
            Self::Boolean(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::Bool(arr.value(row))
                }
            }
            Self::Int8(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::I64(arr.value(row).into())
                }
            }
            Self::Int16(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::I64(arr.value(row).into())
                }
            }
            Self::Int32(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::I64(arr.value(row).into())
                }
            }
            Self::Int64(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::I64(arr.value(row))
                }
            }
            Self::UInt8(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::I64(arr.value(row).into())
                }
            }
            Self::UInt16(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::I64(arr.value(row).into())
                }
            }
            Self::UInt32(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::I64(arr.value(row).into())
                }
            }
            Self::UInt64(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    let value = arr.value(row);
                    i64::try_from(value)
                        .map(CellValue::I64)
                        .unwrap_or_else(|_| CellValue::String(value.to_string()))
                }
            }
            Self::Float16(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::F64(f64::from(arr.value(row)))
                }
            }
            Self::Float32(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::F64(f64::from(arr.value(row)))
                }
            }
            Self::Float64(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::F64(arr.value(row))
                }
            }
            Self::Utf8(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::String(arr.value(row).to_owned())
                }
            }
            Self::LargeUtf8(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::String(arr.value(row).to_owned())
                }
            }
            Self::Utf8View(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::String(arr.value(row).to_owned())
                }
            }
            Self::Binary(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::Bytes(arr.value(row).to_vec())
                }
            }
            Self::LargeBinary(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::Bytes(arr.value(row).to_vec())
                }
            }
            Self::BinaryView(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::Bytes(arr.value(row).to_vec())
                }
            }
            Self::FixedSizeBinary(arr) => {
                if arr.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::Bytes(arr.value(row).to_vec())
                }
            }
            Self::FixedSizeFloatVector { list, child } => {
                if list.is_null(row) {
                    CellValue::Null
                } else {
                    let len = list.value_length() as usize;
                    let start = row * len;
                    CellValue::String(vector_preview_slice(*child, start, len))
                }
            }
            Self::ListFloatVector { list, child } => {
                if list.is_null(row) {
                    CellValue::Null
                } else {
                    let offsets = list.value_offsets();
                    let start = offsets[row] as usize;
                    let end = offsets[row + 1] as usize;
                    CellValue::String(vector_preview_slice(*child, start, end - start))
                }
            }
            Self::LargeListFloatVector { list, child } => {
                if list.is_null(row) {
                    CellValue::Null
                } else {
                    let offsets = list.value_offsets();
                    let start = offsets[row] as usize;
                    let end = offsets[row + 1] as usize;
                    CellValue::String(vector_preview_slice(*child, start, end - start))
                }
            }
            Self::Formatted { array, formatter } => {
                if array.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::String(formatter.value(row).to_string())
                }
            }
            Self::Unsupported { array, message } => {
                if array.is_null(row) {
                    CellValue::Null
                } else {
                    CellValue::String(message.clone())
                }
            }
        }
    }
}

pub fn cell_value(array: &dyn Array, row: usize) -> CellValue {
    if array.is_null(row) {
        return CellValue::Null;
    }
    match array.data_type() {
        DataType::Null => CellValue::Null,
        DataType::Boolean => CellValue::Bool(array.as_boolean().value(row)),
        DataType::Int8 => CellValue::I64(
            array
                .as_primitive::<arrow::datatypes::Int8Type>()
                .value(row)
                .into(),
        ),
        DataType::Int16 => CellValue::I64(
            array
                .as_primitive::<arrow::datatypes::Int16Type>()
                .value(row)
                .into(),
        ),
        DataType::Int32 => CellValue::I64(
            array
                .as_primitive::<arrow::datatypes::Int32Type>()
                .value(row)
                .into(),
        ),
        DataType::Int64 => CellValue::I64(
            array
                .as_primitive::<arrow::datatypes::Int64Type>()
                .value(row),
        ),
        DataType::UInt8 => CellValue::I64(
            array
                .as_primitive::<arrow::datatypes::UInt8Type>()
                .value(row)
                .into(),
        ),
        DataType::UInt16 => CellValue::I64(
            array
                .as_primitive::<arrow::datatypes::UInt16Type>()
                .value(row)
                .into(),
        ),
        DataType::UInt32 => CellValue::I64(
            array
                .as_primitive::<arrow::datatypes::UInt32Type>()
                .value(row)
                .into(),
        ),
        DataType::UInt64 => {
            let value = array
                .as_primitive::<arrow::datatypes::UInt64Type>()
                .value(row);
            i64::try_from(value)
                .map(CellValue::I64)
                .unwrap_or_else(|_| CellValue::String(value.to_string()))
        }
        DataType::Float16 => CellValue::F64(f64::from(
            array
                .as_primitive::<arrow::datatypes::Float16Type>()
                .value(row),
        )),
        DataType::Float32 => CellValue::F64(f64::from(
            array
                .as_primitive::<arrow::datatypes::Float32Type>()
                .value(row),
        )),
        DataType::Float64 => CellValue::F64(
            array
                .as_primitive::<arrow::datatypes::Float64Type>()
                .value(row),
        ),
        DataType::Utf8 => CellValue::String(array.as_string::<i32>().value(row).to_owned()),
        DataType::LargeUtf8 => CellValue::String(array.as_string::<i64>().value(row).to_owned()),
        DataType::Utf8View => CellValue::String(array.as_string_view().value(row).to_owned()),
        DataType::Binary => CellValue::Bytes(array.as_binary::<i32>().value(row).to_vec()),
        DataType::LargeBinary => CellValue::Bytes(array.as_binary::<i64>().value(row).to_vec()),
        DataType::BinaryView => CellValue::Bytes(array.as_binary_view().value(row).to_vec()),
        DataType::FixedSizeBinary(_) => {
            CellValue::Bytes(array.as_fixed_size_binary().value(row).to_vec())
        }
        DataType::FixedSizeList(_, _) => {
            let list = array.as_fixed_size_list();
            if let Some(child) = float_vector_child(list.values().as_ref()) {
                let len = list.value_length() as usize;
                let start = row * len;
                CellValue::String(vector_preview_slice(child, start, len))
            } else {
                CellValue::String(display_value(array, row))
            }
        }
        DataType::List(_) => {
            let list = array.as_list::<i32>();
            if let Some(child) = float_vector_child(list.values().as_ref()) {
                let offsets = list.value_offsets();
                let start = offsets[row] as usize;
                let end = offsets[row + 1] as usize;
                CellValue::String(vector_preview_slice(child, start, end - start))
            } else {
                CellValue::String(display_value(array, row))
            }
        }
        DataType::LargeList(_) => {
            let list = array.as_list::<i64>();
            if let Some(child) = float_vector_child(list.values().as_ref()) {
                let offsets = list.value_offsets();
                let start = offsets[row] as usize;
                let end = offsets[row + 1] as usize;
                CellValue::String(vector_preview_slice(child, start, end - start))
            } else {
                CellValue::String(display_value(array, row))
            }
        }
        _ => CellValue::String(display_value(array, row)),
    }
}

/// One cell with every list component spelled out, for values a user asked to
/// load on demand (the grid cells otherwise keep the short vector preview).
pub fn full_cell_value(array: &dyn Array, row: usize) -> CellValue {
    if array.is_null(row) {
        return CellValue::Null;
    }
    CellValue::String(display_value(array, row))
}

pub fn row_values(batch: &RecordBatch, row: usize) -> Vec<CellValue> {
    let mut cells = Vec::with_capacity(batch.num_columns());
    for column in batch.columns() {
        cells.push(cell_value(column.as_ref(), row));
    }
    cells
}

fn vector_preview_slice(child: FloatVectorChild<'_>, start: usize, len: usize) -> String {
    let mut preview = String::with_capacity(64);
    preview.push('[');
    let shown = len.min(VECTOR_PREVIEW_COMPONENTS);
    for index in 0..shown {
        if index > 0 {
            preview.push_str(", ");
        }
        let elem = start + index;
        match child {
            FloatVectorChild::Float16(arr) => {
                if arr.is_null(elem) {
                    preview.push_str("NULL");
                } else {
                    let _ = write!(preview, "{}", arr.value(elem));
                }
            }
            FloatVectorChild::Float32(arr) => {
                if arr.is_null(elem) {
                    preview.push_str("NULL");
                } else {
                    let _ = write!(preview, "{:?}", arr.value(elem));
                }
            }
            FloatVectorChild::Float64(arr) => {
                if arr.is_null(elem) {
                    preview.push_str("NULL");
                } else {
                    let _ = write!(preview, "{:?}", arr.value(elem));
                }
            }
        }
    }
    if len > shown {
        if shown > 0 {
            preview.push_str(", ");
        }
        preview.push('…');
    }
    let _ = write!(preview, "; {len}]");
    preview
}

fn display_value(array: &dyn Array, row: usize) -> String {
    let options = FormatOptions::new().with_null("NULL");
    ArrayFormatter::try_new(array, &options)
        .map(|formatter| formatter.value(row).to_string())
        .unwrap_or_else(|error| format!("<unsupported Arrow value: {error}>"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{
        ArrayRef, BinaryArray, BinaryViewArray, BooleanArray, Date32Array, Decimal128Array,
        FixedSizeBinaryArray, FixedSizeListArray, Float16Array, Float32Array, Float64Array,
        Int8Array, Int16Array, Int32Array, Int64Array, LargeBinaryArray, LargeListArray,
        LargeStringArray, ListArray, NullArray, StringArray, StringViewArray, StructArray,
        TimestampMicrosecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
    };
    use arrow::buffer::{NullBuffer, OffsetBuffer};
    use arrow::datatypes::{Fields, Schema, TimeUnit};
    use arrow::util::display::ArrayFormatter;
    use std::sync::Arc;

    #[test]
    fn preserves_null_empty_and_unsigned_values() {
        let strings = StringArray::from(vec![Some(""), None, Some("hello")]);
        assert_eq!(cell_value(&strings, 0), CellValue::String(String::new()));
        assert_eq!(cell_value(&strings, 1), CellValue::Null);

        let binary = BinaryArray::from(vec![Some(&b""[..]), None, Some(&b"\0\xff"[..])]);
        assert_eq!(cell_value(&binary, 0), CellValue::Bytes(Vec::new()));
        assert_eq!(cell_value(&binary, 1), CellValue::Null);
        assert_eq!(cell_value(&binary, 2), CellValue::Bytes(vec![0, 255]));

        let integers = Int32Array::from(vec![1, 2]);
        assert_eq!(cell_value(&integers, 1), CellValue::I64(2));
    }

    #[test]
    fn numeric_lists_keep_dimensions_without_expanding_every_component() {
        let values = Float32Array::from((0..12).map(|value| value as f32).collect::<Vec<_>>());
        let field = Field::new("item", DataType::Float32, false);
        let vectors = FixedSizeListArray::new(field.into(), 6, Arc::new(values), None);

        assert_eq!(
            cell_value(&vectors, 0),
            CellValue::String("[0.0, 1.0, 2.0, 3.0, …; 6]".into())
        );
        assert_eq!(
            cell_value(&vectors, 1),
            CellValue::String("[6.0, 7.0, 8.0, 9.0, …; 6]".into())
        );
    }

    #[test]
    fn result_columns_keep_full_arrow_type_and_nullability() {
        let field = Field::new(
            "vector",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 768),
            false,
        );
        let column = result_column(&field);
        assert_eq!(column.name, "vector");
        assert!(column.data_type.contains("768"));
        assert!(!column.nullable);
    }

    #[test]
    fn batch_row_converter_matches_cell_value_for_all_primitive_string_and_binary_types() {
        type F16 = <arrow::datatypes::Float16Type as arrow::datatypes::ArrowPrimitiveType>::Native;
        let f16_one = F16::from_f32(1.5);
        let schema = Arc::new(Schema::new(vec![
            Field::new("nulls", DataType::Null, true),
            Field::new("bools", DataType::Boolean, true),
            Field::new("i8", DataType::Int8, true),
            Field::new("i16", DataType::Int16, true),
            Field::new("i32", DataType::Int32, true),
            Field::new("i64", DataType::Int64, true),
            Field::new("u8", DataType::UInt8, true),
            Field::new("u16", DataType::UInt16, true),
            Field::new("u32", DataType::UInt32, true),
            Field::new("u64", DataType::UInt64, true),
            Field::new("f16", DataType::Float16, true),
            Field::new("f32", DataType::Float32, true),
            Field::new("f64", DataType::Float64, true),
            Field::new("utf8", DataType::Utf8, true),
            Field::new("large_utf8", DataType::LargeUtf8, true),
            Field::new("utf8_view", DataType::Utf8View, true),
            Field::new("bin", DataType::Binary, true),
            Field::new("large_bin", DataType::LargeBinary, true),
            Field::new("bin_view", DataType::BinaryView, true),
            Field::new("fixed_bin", DataType::FixedSizeBinary(2), true),
        ]));
        let columns: Vec<ArrayRef> = vec![
            Arc::new(NullArray::new(3)),
            Arc::new(BooleanArray::from(vec![Some(true), None, Some(false)])),
            Arc::new(Int8Array::from(vec![Some(-8), None, Some(7)])),
            Arc::new(Int16Array::from(vec![Some(-16), None, Some(15)])),
            Arc::new(Int32Array::from(vec![Some(-32), None, Some(31)])),
            Arc::new(Int64Array::from(vec![Some(-64), None, Some(i64::MAX)])),
            Arc::new(UInt8Array::from(vec![Some(8), None, Some(255)])),
            Arc::new(UInt16Array::from(vec![Some(16), None, Some(65535)])),
            Arc::new(UInt32Array::from(vec![Some(32), None, Some(u32::MAX)])),
            Arc::new(UInt64Array::from(vec![Some(64), None, Some(u64::MAX)])),
            Arc::new(Float16Array::from(vec![
                Some(f16_one),
                None,
                Some(F16::ZERO),
            ])),
            Arc::new(Float32Array::from(vec![Some(1.25), None, Some(-0.5)])),
            Arc::new(Float64Array::from(vec![Some(2.5), None, Some(-3.75)])),
            Arc::new(StringArray::from(vec![Some("a"), None, Some("")])),
            Arc::new(LargeStringArray::from(vec![Some("la"), None, Some("lb")])),
            Arc::new(StringViewArray::from(vec![
                Some("va"),
                None,
                Some("longer_view_string"),
            ])),
            Arc::new(BinaryArray::from(vec![
                Some(&b"\x01\x02"[..]),
                None,
                Some(&b""[..]),
            ])),
            Arc::new(LargeBinaryArray::from(vec![
                Some(&b"\x03"[..]),
                None,
                Some(&b"\xff"[..]),
            ])),
            Arc::new(BinaryViewArray::from(vec![
                Some(&b"bv"[..]),
                None,
                Some(&b"0123456789abcdef"[..]),
            ])),
            Arc::new(
                FixedSizeBinaryArray::try_from_sparse_iter_with_size(
                    vec![Some(&b"\xaa\xbb"[..]), None, Some(&b"\x00\x01"[..])].into_iter(),
                    2,
                )
                .unwrap(),
            ),
        ];
        let batch = RecordBatch::try_new(schema, columns).unwrap();
        let converter = BatchRowConverter::new(&batch);
        assert_eq!(converter.num_columns(), batch.num_columns());

        let mut reusable = Vec::new();
        for row in 0..batch.num_rows() {
            let expected = row_values(&batch, row);
            assert_eq!(converter.row(row), expected, "row {row} mismatch");
            converter.row_into(row, &mut reusable);
            assert_eq!(reusable, expected, "row_into {row} mismatch");
            for col in 0..batch.num_columns() {
                assert_eq!(
                    converter.cell(col, row),
                    cell_value(batch.column(col).as_ref(), row),
                    "col {col} row {row} mismatch"
                );
            }
        }
        // Row 1 is all NULLs; row 2 u64::MAX falls back to String.
        assert!(converter.row(1).iter().all(|v| *v == CellValue::Null));
        assert_eq!(
            converter.cell(9, 2),
            CellValue::String(u64::MAX.to_string())
        );
    }

    #[test]
    fn batch_row_converter_matches_formatted_complex_types() {
        let ts = TimestampMicrosecondArray::from(vec![Some(1_700_000_000_000_000), None])
            .with_timezone("UTC");
        let dates = Date32Array::from(vec![Some(19_723), None]);
        let decimals = Decimal128Array::from(vec![Some(12345), None])
            .with_precision_and_scale(10, 2)
            .unwrap();
        let struct_fields = Fields::from(vec![
            Field::new("k", DataType::Utf8, true),
            Field::new("v", DataType::Int32, true),
        ]);
        let structs = StructArray::new(
            struct_fields.clone(),
            vec![
                Arc::new(StringArray::from(vec![Some("alpha"), Some("ignored")])) as ArrayRef,
                Arc::new(Int32Array::from(vec![Some(42), Some(0)])) as ArrayRef,
            ],
            Some(NullBuffer::from(vec![true, false])),
        );
        let int_list_item = Arc::new(Field::new("item", DataType::Int32, true));
        let int_lists = ListArray::new(
            int_list_item.clone(),
            OffsetBuffer::new(vec![0i32, 3, 3].into()),
            Arc::new(Int32Array::from(vec![Some(1), None, Some(3)])),
            Some(NullBuffer::from(vec![true, false])),
        );

        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "ts",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                true,
            ),
            Field::new("dt", DataType::Date32, true),
            Field::new("dec", DataType::Decimal128(10, 2), true),
            Field::new("st", DataType::Struct(struct_fields), true),
            Field::new("ints", DataType::List(int_list_item), true),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(ts),
                Arc::new(dates),
                Arc::new(decimals),
                Arc::new(structs),
                Arc::new(int_lists),
            ],
        )
        .unwrap();

        let converter = BatchRowConverter::new(&batch);
        for row in 0..batch.num_rows() {
            assert_eq!(converter.row(row), row_values(&batch, row), "row {row}");
        }
        assert_eq!(converter.cell(2, 0), CellValue::String("123.45".into()));
        assert_eq!(
            converter.cell(4, 0),
            CellValue::String("[1, NULL, 3]".into())
        );
        assert!(converter.row(1).iter().all(|v| *v == CellValue::Null));
    }

    #[test]
    fn float_vector_previews_handle_f16_f32_f64_nulls_and_slices() {
        type F16 = <arrow::datatypes::Float16Type as arrow::datatypes::ArrowPrimitiveType>::Native;
        // f16 FixedSizeList
        let f16_field = Arc::new(Field::new("item", DataType::Float16, true));
        let f16_values = Float16Array::from(vec![
            Some(F16::from_f32(1.0)),
            None,
            Some(F16::from_f32(2.5)),
            Some(F16::from_f32(3.0)),
            Some(F16::from_f32(4.0)),
            Some(F16::from_f32(5.0)),
            Some(F16::from_f32(6.0)),
            Some(F16::from_f32(7.0)),
            Some(F16::from_f32(8.0)),
            Some(F16::from_f32(9.0)),
        ]);
        let f16_fixed = FixedSizeListArray::new(
            f16_field.clone(),
            5,
            Arc::new(f16_values),
            Some(NullBuffer::from(vec![true, false])),
        );

        // f32 List (empty, short with null, long, null row)
        let f32_field = Arc::new(Field::new("item", DataType::Float32, true));
        let f32_list = ListArray::new(
            f32_field.clone(),
            OffsetBuffer::new(vec![0i32, 0, 2, 7, 7].into()),
            Arc::new(Float32Array::from(vec![
                Some(1.0),
                None,
                Some(0.0),
                Some(1.5),
                Some(-2.0),
                Some(3.25),
                Some(4.0),
            ])),
            Some(NullBuffer::from(vec![true, true, true, false])),
        );

        // f64 LargeList
        let f64_field = Arc::new(Field::new("item", DataType::Float64, false));
        let f64_large = LargeListArray::new(
            f64_field.clone(),
            OffsetBuffer::new(vec![0i64, 5, 7].into()),
            Arc::new(Float64Array::from(vec![
                0.0, 1.0, 2.0, 3.0, 4.0, 10.5, -20.25,
            ])),
            None,
        );

        // Check exact parity with ArrayFormatter for f16/f32/f64
        let f16_row0_ref = f16_fixed.value(0);
        let opts = FormatOptions::new().with_null("NULL");
        let f16_fmt = ArrayFormatter::try_new(f16_row0_ref.as_ref(), &opts).unwrap();
        let expected_f16 = format!(
            "[{}, {}, {}, {}, …; 5]",
            f16_fmt.value(0),
            f16_fmt.value(1),
            f16_fmt.value(2),
            f16_fmt.value(3),
        );
        assert_eq!(
            cell_value(&f16_fixed, 0),
            CellValue::String(expected_f16.clone())
        );
        assert_eq!(cell_value(&f16_fixed, 1), CellValue::Null);

        // Sliced FixedSizeList and sliced List
        let f32_values = Float32Array::from((0..15).map(|v| v as f32).collect::<Vec<_>>());
        let f32_fixed = FixedSizeListArray::new(
            Arc::new(Field::new("item", DataType::Float32, false)),
            5,
            Arc::new(f32_values),
            None,
        );
        let f32_fixed_sliced = f32_fixed.slice(1, 2);
        let f32_list_sliced = f32_list.slice(1, 2);

        let schema = Arc::new(Schema::new(vec![
            Field::new("f16_fixed", f16_fixed.data_type().clone(), true),
            Field::new(
                "f32_fixed_sliced",
                f32_fixed_sliced.data_type().clone(),
                true,
            ),
            Field::new("f32_list_sliced", f32_list_sliced.data_type().clone(), true),
            Field::new("f64_large", f64_large.data_type().clone(), true),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(f16_fixed),
                Arc::new(f32_fixed_sliced),
                Arc::new(f32_list_sliced),
                Arc::new(f64_large),
            ],
        )
        .unwrap();

        let converter = BatchRowConverter::new(&batch);
        assert_eq!(converter.cell(0, 0), CellValue::String(expected_f16));
        assert_eq!(converter.cell(0, 1), CellValue::Null);
        assert_eq!(
            converter.cell(1, 0),
            CellValue::String("[5.0, 6.0, 7.0, 8.0, …; 5]".into())
        );
        assert_eq!(
            converter.cell(1, 1),
            CellValue::String("[10.0, 11.0, 12.0, 13.0, …; 5]".into())
        );
        assert_eq!(
            converter.cell(2, 0),
            CellValue::String("[1.0, NULL; 2]".into())
        );
        assert_eq!(
            converter.cell(2, 1),
            CellValue::String("[0.0, 1.5, -2.0, 3.25, …; 5]".into())
        );
        assert_eq!(
            converter.cell(3, 0),
            CellValue::String("[0.0, 1.0, 2.0, 3.0, …; 5]".into())
        );
        assert_eq!(
            converter.cell(3, 1),
            CellValue::String("[10.5, -20.25; 2]".into())
        );
        // Empty list row on unsliced f32_list
        assert_eq!(cell_value(&f32_list, 0), CellValue::String("[; 0]".into()));
        assert_eq!(cell_value(&f32_list, 3), CellValue::Null);

        for row in 0..batch.num_rows() {
            assert_eq!(converter.row(row), row_values(&batch, row), "row {row}");
        }
    }
}
