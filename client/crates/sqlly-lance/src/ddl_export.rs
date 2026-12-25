//! Schema export: Arrow text, JSON Schema, and Python or Rust LanceDB
//! table-creation code.

use super::*;

pub fn export_schema_code(schema: &SchemaMetadata, format: SchemaExportFormat) -> String {
    match format {
        SchemaExportFormat::ArrowText => render_arrow_schema(schema),
        SchemaExportFormat::JsonSchema => render_json_schema(schema),
        SchemaExportFormat::PythonLanceDb => render_python_schema(schema),
        SchemaExportFormat::RustLanceDb => render_rust_schema(schema),
    }
}

pub(super) fn render_arrow_schema(schema: &SchemaMetadata) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "// Table `{}` at version {}",
        schema.table, schema.resolved_version
    ));
    for field in schema.arrow_schema.fields() {
        let nullability = if field.is_nullable() {
            "nullable"
        } else {
            "not null"
        };
        lines.push(format!(
            "{}: {:?} ({nullability})",
            field.name(),
            field.data_type()
        ));
    }
    lines.join("\n")
}

pub(super) fn render_json_schema(schema: &SchemaMetadata) -> String {
    let fields = schema
        .arrow_schema
        .fields()
        .iter()
        .map(|field| {
            serde_json::json!({
                "name": field.name(),
                "data_type": format!("{:?}", field.data_type()),
                "nullable": field.is_nullable(),
                "metadata": field.metadata(),
            })
        })
        .collect::<Vec<_>>();
    let document = serde_json::json!({
        "table": schema.table,
        "resolved_version": schema.resolved_version,
        "schema_metadata": schema.arrow_schema.metadata(),
        "fields": fields,
        "vector_candidates": schema.vector_column_descriptors().iter().map(|candidate| {
            serde_json::json!({
                "path": candidate.path,
                "kind": candidate.kind,
                "dimensions": candidate.dimensions,
                "bit_dimensions": candidate.bit_dimensions,
                "element_type": format!("{:?}", candidate.element_type),
                "is_large_list": candidate.is_large_list,
                "nullable": candidate.nullable,
            })
        }).collect::<Vec<_>>(),
    });
    serde_json::to_string_pretty(&document).unwrap_or_else(|_| "{}".to_owned())
}

pub(super) fn render_python_schema(schema: &SchemaMetadata) -> String {
    let mut lines = vec![
        "import lancedb".to_owned(),
        "import pyarrow as pa".to_owned(),
        String::new(),
        "schema = pa.schema([".to_owned(),
    ];
    for field in schema.arrow_schema.fields() {
        let py_type = python_arrow_type(field.data_type());
        let nullable = if field.is_nullable() { "True" } else { "False" };
        // Python has no inline comments, so a lossy mapping is noted after the whole line.
        let note = if python_type_is_exact(field.data_type()) {
            String::new()
        } else {
            format!("  # {:?} exported as string", field.data_type())
        };
        lines.push(format!(
            "    pa.field({}, {py_type}, nullable={nullable}),{note}",
            python_literal(field.name())
        ));
    }
    lines.push("])".to_owned());
    lines.push(String::new());
    lines.push("db = lancedb.connect(\"./path/to/lancedb\")".to_owned());
    lines.push(format!(
        "db.create_table({}, schema=schema)",
        python_literal(&schema.table)
    ));
    lines.join("\n")
}

fn python_time_unit(unit: TimeUnit) -> &'static str {
    match unit {
        TimeUnit::Second => "s",
        TimeUnit::Millisecond => "ms",
        TimeUnit::Microsecond => "us",
        TimeUnit::Nanosecond => "ns",
    }
}

pub(super) fn python_arrow_type(data_type: &DataType) -> String {
    match data_type {
        DataType::Null => "pa.null()".to_owned(),
        DataType::Boolean => "pa.bool_()".to_owned(),
        DataType::Int8 => "pa.int8()".to_owned(),
        DataType::Int16 => "pa.int16()".to_owned(),
        DataType::Int32 => "pa.int32()".to_owned(),
        DataType::Int64 => "pa.int64()".to_owned(),
        DataType::UInt8 => "pa.uint8()".to_owned(),
        DataType::UInt16 => "pa.uint16()".to_owned(),
        DataType::UInt32 => "pa.uint32()".to_owned(),
        DataType::UInt64 => "pa.uint64()".to_owned(),
        DataType::Float16 => "pa.float16()".to_owned(),
        DataType::Float32 => "pa.float32()".to_owned(),
        DataType::Float64 => "pa.float64()".to_owned(),
        DataType::Utf8 => "pa.string()".to_owned(),
        DataType::LargeUtf8 => "pa.large_string()".to_owned(),
        DataType::Binary => "pa.binary()".to_owned(),
        DataType::LargeBinary => "pa.large_binary()".to_owned(),
        DataType::FixedSizeBinary(size) => format!("pa.binary({size})"),
        DataType::Date32 => "pa.date32()".to_owned(),
        DataType::Date64 => "pa.date64()".to_owned(),
        DataType::Time32(unit) => format!("pa.time32({:?})", python_time_unit(*unit)),
        DataType::Time64(unit) => format!("pa.time64({:?})", python_time_unit(*unit)),
        DataType::Duration(unit) => format!("pa.duration({:?})", python_time_unit(*unit)),
        DataType::Timestamp(unit, Some(tz)) => {
            format!(
                "pa.timestamp({:?}, tz={})",
                python_time_unit(*unit),
                python_literal(tz)
            )
        }
        DataType::Timestamp(unit, None) => {
            format!("pa.timestamp({:?})", python_time_unit(*unit))
        }
        DataType::Decimal128(precision, scale) => {
            format!("pa.decimal128({precision}, {scale})")
        }
        DataType::Decimal256(precision, scale) => {
            format!("pa.decimal256({precision}, {scale})")
        }
        DataType::FixedSizeList(item, size) => {
            format!("pa.list_({}, {size})", python_arrow_type(item.data_type()))
        }
        DataType::List(item) => format!("pa.list_({})", python_arrow_type(item.data_type())),
        DataType::LargeList(item) => {
            format!("pa.large_list({})", python_arrow_type(item.data_type()))
        }
        DataType::Struct(fields) => format!(
            "pa.struct([{}])",
            fields
                .iter()
                .map(|field| format!(
                    "pa.field({}, {}, nullable={})",
                    python_literal(field.name()),
                    python_arrow_type(field.data_type()),
                    if field.is_nullable() { "True" } else { "False" }
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => "pa.string()".to_owned(),
    }
}

/// Whether [`python_arrow_type`] maps `data_type` without falling back to a string.
pub(super) fn python_type_is_exact(data_type: &DataType) -> bool {
    match data_type {
        DataType::Null
        | DataType::Boolean
        | DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32
        | DataType::UInt64
        | DataType::Float16
        | DataType::Float32
        | DataType::Float64
        | DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::FixedSizeBinary(_)
        | DataType::Date32
        | DataType::Date64
        | DataType::Time32(_)
        | DataType::Time64(_)
        | DataType::Duration(_)
        | DataType::Timestamp(_, _)
        | DataType::Decimal128(_, _)
        | DataType::Decimal256(_, _) => true,
        DataType::FixedSizeList(item, _) | DataType::List(item) | DataType::LargeList(item) => {
            python_type_is_exact(item.data_type())
        }
        DataType::Struct(fields) => fields
            .iter()
            .all(|field| python_type_is_exact(field.data_type())),
        _ => false,
    }
}

/// A double-quoted Python string literal (JSON string escapes are valid Python).
pub(super) fn python_literal(value: &str) -> String {
    serde_json::to_string(value).expect("strings always encode")
}

pub(super) fn render_rust_schema(schema: &SchemaMetadata) -> String {
    let mut lines = vec![
        "use std::sync::Arc;".to_owned(),
        "use arrow_schema::{DataType, Field, Schema};".to_owned(),
        String::new(),
        "let schema = Arc::new(Schema::new(vec![".to_owned(),
    ];
    for field in schema.arrow_schema.fields() {
        let rust_type = rust_arrow_type(field.data_type());
        lines.push(format!(
            "    Field::new({:?}, {rust_type}, {}),",
            field.name(),
            field.is_nullable()
        ));
    }
    lines.push("]));".to_owned());
    lines.push("let db = lancedb::connect(\"./path/to/lancedb\").execute().await?;".to_owned());
    lines.push(format!(
        "db.create_empty_table({:?}, schema).execute().await?;",
        schema.table
    ));
    lines.join("\n")
}

fn rust_time_unit(unit: TimeUnit) -> &'static str {
    match unit {
        TimeUnit::Second => "arrow_schema::TimeUnit::Second",
        TimeUnit::Millisecond => "arrow_schema::TimeUnit::Millisecond",
        TimeUnit::Microsecond => "arrow_schema::TimeUnit::Microsecond",
        TimeUnit::Nanosecond => "arrow_schema::TimeUnit::Nanosecond",
    }
}

fn rust_field(field: &Field) -> String {
    format!(
        "Arc::new(Field::new({:?}, {}, {}))",
        field.name(),
        rust_arrow_type(field.data_type()),
        field.is_nullable()
    )
}

pub(super) fn rust_arrow_type(data_type: &DataType) -> String {
    match data_type {
        DataType::Null => "DataType::Null".to_owned(),
        DataType::Boolean => "DataType::Boolean".to_owned(),
        DataType::Int8 => "DataType::Int8".to_owned(),
        DataType::Int16 => "DataType::Int16".to_owned(),
        DataType::Int32 => "DataType::Int32".to_owned(),
        DataType::Int64 => "DataType::Int64".to_owned(),
        DataType::UInt8 => "DataType::UInt8".to_owned(),
        DataType::UInt16 => "DataType::UInt16".to_owned(),
        DataType::UInt32 => "DataType::UInt32".to_owned(),
        DataType::UInt64 => "DataType::UInt64".to_owned(),
        DataType::Float16 => "DataType::Float16".to_owned(),
        DataType::Float32 => "DataType::Float32".to_owned(),
        DataType::Float64 => "DataType::Float64".to_owned(),
        DataType::Utf8 => "DataType::Utf8".to_owned(),
        DataType::LargeUtf8 => "DataType::LargeUtf8".to_owned(),
        DataType::Utf8View => "DataType::Utf8View".to_owned(),
        DataType::Binary => "DataType::Binary".to_owned(),
        DataType::LargeBinary => "DataType::LargeBinary".to_owned(),
        DataType::BinaryView => "DataType::BinaryView".to_owned(),
        DataType::FixedSizeBinary(size) => format!("DataType::FixedSizeBinary({size})"),
        DataType::Date32 => "DataType::Date32".to_owned(),
        DataType::Date64 => "DataType::Date64".to_owned(),
        DataType::Time32(unit) => format!("DataType::Time32({})", rust_time_unit(*unit)),
        DataType::Time64(unit) => format!("DataType::Time64({})", rust_time_unit(*unit)),
        DataType::Duration(unit) => format!("DataType::Duration({})", rust_time_unit(*unit)),
        DataType::Timestamp(unit, Some(tz)) => {
            format!(
                "DataType::Timestamp({}, Some({:?}.into()))",
                rust_time_unit(*unit),
                tz.as_ref()
            )
        }
        DataType::Timestamp(unit, None) => {
            format!("DataType::Timestamp({}, None)", rust_time_unit(*unit))
        }
        DataType::Decimal128(precision, scale) => {
            format!("DataType::Decimal128({precision}, {scale})")
        }
        DataType::Decimal256(precision, scale) => {
            format!("DataType::Decimal256({precision}, {scale})")
        }
        DataType::FixedSizeList(item, size) => {
            format!("DataType::FixedSizeList({}, {size})", rust_field(item))
        }
        DataType::List(item) => format!("DataType::List({})", rust_field(item)),
        DataType::LargeList(item) => format!("DataType::LargeList({})", rust_field(item)),
        DataType::Struct(fields) => format!(
            "DataType::Struct(vec![{}].into())",
            fields
                .iter()
                .map(|field| rust_field(field))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        DataType::Map(entries, sorted) => {
            format!("DataType::Map({}, {sorted})", rust_field(entries))
        }
        other => format!("DataType::Utf8 /* {other:?} */"),
    }
}
