use std::collections::HashSet;

use arrow_schema::{DataType, Field, Schema};

use super::{MAX_TRANSFER_COLUMNS, invalid};
use crate::adapter::validate_table_name;
use crate::error::{LanceError, Result};

pub(super) fn validate_schema(schema: &Schema, parameter: &'static str) -> Result<()> {
    if schema.fields().is_empty() || schema.fields().len() > MAX_TRANSFER_COLUMNS {
        return Err(invalid(
            parameter,
            format!("schema must contain 1..={MAX_TRANSFER_COLUMNS} columns"),
        ));
    }
    let mut names = HashSet::new();
    for field in schema.fields() {
        if field.name().is_empty() || field.name().contains('\0') {
            return Err(invalid(
                parameter,
                "column names must be nonempty and NUL-free",
            ));
        }
        if !names.insert(field.name()) {
            return Err(invalid(
                parameter,
                format!("duplicate column `{}`", field.name()),
            ));
        }
        validate_vector_field(field, parameter)?;
    }
    Ok(())
}

pub(super) fn validate_vector_field(field: &Field, parameter: &'static str) -> Result<()> {
    match field.data_type() {
        DataType::FixedSizeList(element, dimensions) => {
            if *dimensions <= 0 {
                return Err(invalid(
                    parameter,
                    format!("vector `{}` must have a positive dimension", field.name()),
                ));
            }
            if !matches!(
                element.data_type(),
                DataType::Float16 | DataType::Float32 | DataType::Float64
            ) {
                return Err(invalid(
                    parameter,
                    format!(
                        "vector `{}` must contain floating-point values",
                        field.name()
                    ),
                ));
            }
        }
        DataType::Struct(children) => {
            for child in children {
                validate_vector_field(child, parameter)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn validate_vector_mapping(
    source_name: &str,
    source: &DataType,
    target: &DataType,
) -> Result<()> {
    if let (
        DataType::FixedSizeList(_, source_dimensions),
        DataType::FixedSizeList(_, target_dimensions),
    ) = (source, target)
        && source_dimensions != target_dimensions
    {
        return Err(LanceError::VectorDimension {
            column: source_name.to_owned(),
            expected: usize::try_from(*target_dimensions).unwrap_or(0),
            actual: usize::try_from(*source_dimensions).unwrap_or(0),
        });
    }
    Ok(())
}

pub(super) fn validate_table(table: &str) -> Result<()> {
    validate_table_name(table)
}
