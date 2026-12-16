//! Shape, predicate, append and expression validation for mutation intents.

use super::*;

pub(super) fn validate_options(options: MutationPreviewOptions) -> Result<()> {
    if options.sample_limit == 0 || options.sample_limit > MAX_MUTATION_SAMPLE_LIMIT {
        return Err(LanceError::invalid_input(
            "sample_limit",
            format!("sample limit must be in 1..={MAX_MUTATION_SAMPLE_LIMIT}"),
        ));
    }
    if matches!(options.approval_expiry, ApprovalExpiry::ExpiresAfter(duration) if duration.is_zero())
    {
        return Err(LanceError::invalid_input(
            "approval_expiry",
            "an expiring approval must have a positive lifetime",
        ));
    }
    Ok(())
}

pub(super) fn expiry_time(expiry: ApprovalExpiry) -> Result<Option<DateTime<Utc>>> {
    match expiry {
        ApprovalExpiry::NonExpiring => Ok(None),
        ApprovalExpiry::ExpiresAfter(duration) => {
            let duration = chrono::Duration::from_std(duration).map_err(|_| {
                LanceError::invalid_input("approval_expiry", "expiry duration is out of range")
            })?;
            Utc::now()
                .checked_add_signed(duration)
                .map(Some)
                .ok_or_else(|| {
                    LanceError::invalid_input("approval_expiry", "expiry time is out of range")
                })
        }
    }
}

pub(super) fn validate_intent_shape(intent: &MutationIntent) -> Result<()> {
    validate_table_name(intent.table())?;
    match intent {
        MutationIntent::Append { batches, .. } => {
            if batches.is_empty() || batches.len() > MAX_MUTATION_BATCHES {
                return Err(LanceError::invalid_input(
                    "batches",
                    format!("append requires 1..={MAX_MUTATION_BATCHES} batches"),
                ));
            }
            append_row_count(batches)?;
        }
        MutationIntent::Delete {
            predicate,
            expected_count,
            ..
        } => validate_predicate(predicate, *expected_count)?,
        MutationIntent::Update {
            predicate,
            assignments,
            expected_count,
            ..
        } => {
            validate_predicate(predicate, *expected_count)?;
            if assignments.is_empty() || assignments.len() > MAX_UPDATE_ASSIGNMENTS {
                return Err(LanceError::invalid_input(
                    "assignments",
                    format!("update requires 1..={MAX_UPDATE_ASSIGNMENTS} assignments"),
                ));
            }
            for (column, expression) in assignments {
                if column.is_empty() || column.contains(['.', '\0']) {
                    return Err(LanceError::invalid_input(
                        "assignments",
                        "updated columns must be nonempty top-level identifiers",
                    ));
                }
                if expression.trim().is_empty()
                    || expression.len() > MAX_SQL_BYTES
                    || expression.contains('\0')
                {
                    return Err(LanceError::invalid_input(
                        "assignments",
                        "update expressions must be nonempty, bounded, and NUL-free",
                    ));
                }
            }
        }
        MutationIntent::Restore { version, .. } => {
            if *version == 0 {
                return Err(LanceError::invalid_input(
                    "version",
                    "dataset versions start at 1",
                ));
            }
        }
        MutationIntent::Merge {
            batches, options, ..
        } => {
            if batches.is_empty() || batches.len() > MAX_MUTATION_BATCHES {
                return Err(LanceError::invalid_input(
                    "batches",
                    format!("merge requires 1..={MAX_MUTATION_BATCHES} batches"),
                ));
            }
            merge::validate_shape(batches, options)?;
        }
        MutationIntent::AddColumns { columns, .. } => schema::validate_add_shape(columns)?,
        MutationIntent::DropColumns { columns, .. } => schema::validate_drop_shape(columns)?,
        MutationIntent::AlterColumns { changes, .. } => schema::validate_alter_shape(changes)?,
    }
    Ok(())
}

pub(super) fn validate_predicate(predicate: &str, expected_count: u64) -> Result<()> {
    if predicate.trim().is_empty() || predicate.len() > MAX_SQL_BYTES || predicate.contains('\0') {
        return Err(LanceError::invalid_input(
            "predicate",
            "mutation predicates must be nonempty, bounded, and NUL-free",
        ));
    }
    if expected_count == 0 {
        return Err(LanceError::invalid_input(
            "expected_count",
            "update and delete require an expected match count of at least one",
        ));
    }
    Ok(())
}

pub(super) fn append_row_count(batches: &[RecordBatch]) -> Result<u64> {
    let mut total = 0_u64;
    for batch in batches {
        total = total
            .checked_add(batch.num_rows() as u64)
            .ok_or_else(|| LanceError::invalid_input("batches", "append row count overflow"))?;
    }
    if total == 0 || total > MAX_MUTATION_ROWS as u64 {
        return Err(LanceError::invalid_input(
            "batches",
            format!("append requires 1..={MAX_MUTATION_ROWS} rows"),
        ));
    }
    Ok(total)
}

pub(super) fn validate_append(schema: &ArrowSchema, batches: &[RecordBatch]) -> Result<()> {
    append_row_count(batches)?;
    for batch in batches {
        if batch.num_columns() != schema.fields().len() {
            return Err(LanceError::invalid_input(
                "batches",
                format!(
                    "append batch has {} columns; expected {}",
                    batch.num_columns(),
                    schema.fields().len()
                ),
            ));
        }
        for (index, (expected, column)) in schema.fields().iter().zip(batch.columns()).enumerate() {
            let actual = batch.schema().field(index).clone();
            if expected.name() != actual.name() {
                return Err(LanceError::invalid_input(
                    "batches",
                    format!(
                        "append column {index} is `{}`; expected `{}`",
                        actual.name(),
                        expected.name()
                    ),
                ));
            }
            if let (
                DataType::FixedSizeList(_, expected_dimensions),
                DataType::FixedSizeList(_, actual_dimensions),
            ) = (expected.data_type(), actual.data_type())
                && expected_dimensions != actual_dimensions
            {
                return Err(LanceError::VectorDimension {
                    column: expected.name().clone(),
                    expected: usize::try_from(*expected_dimensions).unwrap_or(0),
                    actual: usize::try_from(*actual_dimensions).unwrap_or(0),
                });
            }
            if expected.data_type() != actual.data_type() {
                return Err(LanceError::invalid_input(
                    "batches",
                    format!(
                        "append column `{}` has type {}; expected {}",
                        expected.name(),
                        actual.data_type(),
                        expected.data_type()
                    ),
                ));
            }
            if !expected.is_nullable() && column.null_count() != 0 {
                return Err(LanceError::invalid_input(
                    "batches",
                    format!("append column `{}` is not nullable", expected.name()),
                ));
            }
            column
                .to_data()
                .validate_full()
                .map_err(LanceError::arrow("validate append array"))?;
            validate_finite_vector(expected.name(), column.as_ref())?;
        }
    }
    Ok(())
}

pub(super) fn validate_finite_vector(column: &str, array: &dyn Array) -> Result<()> {
    let Some(vectors) = array.as_any().downcast_ref::<FixedSizeListArray>() else {
        return Ok(());
    };
    let dimensions = usize::try_from(vectors.value_length()).unwrap_or(0);
    if dimensions == 0 || vectors.is_empty() {
        return Ok(());
    }
    let start = vectors.offset() * dimensions;
    let len = vectors.len() * dimensions;
    let values = vectors.values().slice(start, len);
    let invalid = if let Some(values) = values.as_any().downcast_ref::<Float32Array>() {
        find_non_finite_row(
            vectors,
            dimensions,
            values.null_count() == 0,
            values.values(),
            |index| !values.is_null(index) && !values.value(index).is_finite(),
            |value| !value.is_finite(),
        )
    } else if let Some(values) = values.as_any().downcast_ref::<Float64Array>() {
        find_non_finite_row(
            vectors,
            dimensions,
            values.null_count() == 0,
            values.values(),
            |index| !values.is_null(index) && !values.value(index).is_finite(),
            |value| !value.is_finite(),
        )
    } else if let Some(values) = values.as_any().downcast_ref::<Float16Array>() {
        find_non_finite_row(
            vectors,
            dimensions,
            values.null_count() == 0,
            values.values(),
            |index| !values.is_null(index) && !values.value(index).to_f32().is_finite(),
            |value| !value.to_f32().is_finite(),
        )
    } else {
        None
    };
    if let Some(row) = invalid {
        return Err(LanceError::NonFiniteDataVector {
            column: column.to_owned(),
            row,
        });
    }
    Ok(())
}

fn find_non_finite_row<T: Copy>(
    vectors: &FixedSizeListArray,
    dimensions: usize,
    child_no_nulls: bool,
    raw: &[T],
    is_non_finite_at: impl Fn(usize) -> bool,
    is_non_finite_value: impl Fn(T) -> bool,
) -> Option<usize> {
    if vectors.null_count() == 0 && child_no_nulls {
        return raw
            .iter()
            .position(|&value| is_non_finite_value(value))
            .map(|index| index / dimensions);
    }
    for row in 0..vectors.len() {
        if vectors.is_null(row) {
            continue;
        }
        let base = row * dimensions;
        if child_no_nulls {
            if raw[base..base + dimensions]
                .iter()
                .any(|&value| is_non_finite_value(value))
            {
                return Some(row);
            }
        } else if (base..base + dimensions).any(&is_non_finite_at) {
            return Some(row);
        }
    }
    None
}

pub(super) fn validate_update(
    dataset: &Dataset,
    predicate: &str,
    assignments: &BTreeMap<String, String>,
) -> Result<()> {
    let schema = ArrowSchema::from(dataset.schema());
    validate_stable_expression(&schema, predicate, "predicate")?;
    for expression in assignments.values() {
        validate_stable_expression(&schema, expression, "assignments")?;
    }
    let mut builder = UpdateBuilder::new(Arc::new(dataset.clone()))
        .update_where(predicate)
        .map_err(LanceError::lance("validate update predicate"))?;
    for (column, expression) in assignments {
        builder = builder
            .set(column, expression)
            .map_err(LanceError::lance("validate update assignment"))?;
    }
    builder.build().map_err(LanceError::lance("plan update"))?;
    Ok(())
}

pub(super) fn validate_stable_expression(
    schema: &ArrowSchema,
    expression: &str,
    parameter: &'static str,
) -> Result<()> {
    let schema = DFSchema::try_from(schema.clone()).map_err(LanceError::datafusion(
        "prepare mutation expression validation",
    ))?;
    let expression = crate::sql::scoped_context()
        .parse_sql_expr(expression, &schema)
        .map_err(LanceError::datafusion("parse mutation expression"))?;
    let non_immutable = expression
        .exists(|node| {
            Ok(match node {
                Expr::ScalarFunction(function) => {
                    function.func.signature().volatility != Volatility::Immutable
                }
                Expr::Placeholder(_) | Expr::ScalarVariable(..) => true,
                _ => false,
            })
        })
        .map_err(LanceError::datafusion(
            "validate mutation expression stability",
        ))?;
    if non_immutable || expression.is_volatile() {
        return Err(LanceError::invalid_input(
            parameter,
            "mutation predicates and assignments must use immutable expressions",
        ));
    }
    Ok(())
}

pub(super) async fn matching_count(
    dataset: &Dataset,
    predicate: &str,
    cancellation: &CancellationToken,
) -> Result<u64> {
    let schema = ArrowSchema::from(dataset.schema());
    validate_stable_expression(&schema, predicate, "predicate")?;
    let predicate = predicate.to_owned();
    let count = cancellable(
        async {
            dataset
                .count_rows(Some(predicate))
                .await
                .map_err(LanceError::lance("count mutation matches"))
        },
        cancellation,
    )
    .await?;
    u64::try_from(count)
        .map_err(|_| LanceError::invalid_input("expected_count", "match count exceeds u64"))
}

pub(super) fn ensure_expected_count(expected: u64, actual: u64) -> Result<()> {
    if expected != actual {
        return Err(LanceError::ExpectedRowCount { expected, actual });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use arrow::buffer::NullBuffer;
    use arrow_schema::Field;

    use super::*;

    #[test]
    fn validate_finite_vector_respects_slices_and_null_rows() {
        let field = Arc::new(Field::new("item", DataType::Float32, true));
        // Row 0: NaN (outside slice)
        // Row 1: finite [1.0, 2.0]
        // Row 2: NULL list row whose backing buffer holds +inf
        // Row 3: [3.0, -inf] (non-finite)
        let values = Arc::new(Float32Array::from(vec![
            f32::NAN,
            0.0,
            1.0,
            2.0,
            f32::INFINITY,
            0.0,
            3.0,
            f32::NEG_INFINITY,
        ]));
        let nulls = NullBuffer::from(vec![true, true, false, true]);
        let vectors = FixedSizeListArray::new(field, 2, values, Some(nulls));

        // Full array fails on row 0.
        assert!(matches!(
            validate_finite_vector("embedding", &vectors),
            Err(LanceError::NonFiniteDataVector { row: 0, .. })
        ));

        // Slice covering rows 1..3 (finite row + NULL row with inf backing) succeeds!
        let middle = vectors.slice(1, 2);
        assert!(validate_finite_vector("embedding", &middle).is_ok());

        // Slice covering rows 1..4 fails at row 2 relative to the slice (row 3 of original).
        let tail = vectors.slice(1, 3);
        assert!(matches!(
            validate_finite_vector("embedding", &tail),
            Err(LanceError::NonFiniteDataVector { row: 2, .. })
        ));
    }

    #[test]
    fn validate_finite_vector_handles_float64_and_nullable_child_elements() {
        let field = Arc::new(Field::new("item", DataType::Float64, true));
        let values = Arc::new(Float64Array::from(vec![
            Some(f64::NAN),
            Some(1.0),
            Some(2.0),
            None,
            Some(3.0),
            Some(f64::INFINITY),
        ]));
        let vectors = FixedSizeListArray::new(field, 2, values, None);
        // Slice covering row 1 ([Some(2.0), None]) passes.
        assert!(validate_finite_vector("v64", &vectors.slice(1, 1)).is_ok());
        // Slice covering rows 1..3 fails at slice row 1 (original row 2).
        assert!(matches!(
            validate_finite_vector("v64", &vectors.slice(1, 2)),
            Err(LanceError::NonFiniteDataVector { row: 1, .. })
        ));
    }
}
