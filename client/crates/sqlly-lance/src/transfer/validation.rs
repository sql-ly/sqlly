use arrow_array::{
    Array, BooleanArray, FixedSizeListArray, Float16Array, Float32Array, Float64Array, RecordBatch,
    StructArray,
};
use arrow_schema::{ArrowError, DataType, Field, Schema, SchemaRef};

use super::csv_nested::CellErrors;
use super::export::ExportOptions;
use super::import::{
    ImportInspectionOptions, ImportOptions, ImportRejection, RejectionPolicy, RejectionReason,
};
use super::{
    DEFAULT_IMPORT_REJECTION_DETAILS, MAX_IMPORT_SAMPLE_ROWS, MAX_TRANSFER_BATCH_ROWS,
    MAX_TRANSFER_FILE_BYTES, MAX_TRANSFER_ROWS, arrow_error, invalid,
};
use crate::error::Result;

pub(super) enum BatchValidation {
    AllValid,
    NoneValid,
    Partial(BooleanArray),
}

pub(super) struct RejectionLog<'a> {
    pub(super) rejections: &'a mut Vec<ImportRejection>,
    pub(super) rejected_rows: &'a mut u64,
    pub(super) quarantined_rows: Option<&'a mut u64>,
    pub(super) truncated: &'a mut bool,
}

impl RejectionLog<'_> {
    fn push(&mut self, detail_limit: usize, rejection: ImportRejection) {
        if self.rejections.len() < detail_limit {
            self.rejections.push(rejection);
        } else {
            *self.truncated = true;
        }
    }
}

pub(super) fn validate_batch_arrays(batch: &RecordBatch) -> std::result::Result<(), ArrowError> {
    for column in batch.columns() {
        column.to_data().validate_full()?;
    }
    Ok(())
}

/// Computes the logical memory size of a batch, avoiding buffer-capacity
/// overcounting when `batch` is a zero-copy slice of a larger parent batch.
pub(super) fn logical_batch_memory_bytes(
    batch: &RecordBatch,
    slice_parent: Option<(usize, usize)>,
) -> usize {
    if batch.num_rows() == 0 {
        return 0;
    }
    if let Some((parent_rows, parent_bytes)) = slice_parent
        && parent_rows > 0
        && batch.num_rows() < parent_rows
    {
        let proportional =
            (parent_bytes as u128).saturating_mul(batch.num_rows() as u128) / (parent_rows as u128);
        return usize::try_from(proportional).unwrap_or(usize::MAX).max(1);
    }
    batch.get_array_memory_size()
}

pub(super) fn validate_export_options(options: ExportOptions) -> Result<()> {
    validate_limits(options.max_rows, options.max_bytes, options.batch_rows)
}

pub(super) fn validate_inspection_options(options: ImportInspectionOptions) -> Result<()> {
    validate_limits(
        options.sample_rows as u64,
        options.max_file_bytes,
        options.batch_rows,
    )?;
    if options.sample_rows == 0 || options.sample_rows > MAX_IMPORT_SAMPLE_ROWS {
        return Err(invalid(
            "sample_rows",
            format!("sample rows must be in 1..={MAX_IMPORT_SAMPLE_ROWS}"),
        ));
    }
    if options.csv_delimiter == b'\n' || options.csv_delimiter == b'\r' {
        return Err(invalid("csv_delimiter", "delimiter cannot be a line break"));
    }
    Ok(())
}

pub(super) fn validate_import_options(options: ImportOptions) -> Result<()> {
    validate_limits(options.max_rows, options.max_file_bytes, options.batch_rows)?;
    if options.max_memory_bytes == 0 {
        return Err(invalid("max_memory_bytes", "memory limit must be positive"));
    }
    if options.rejection_detail_limit == 0
        || options.rejection_detail_limit > DEFAULT_IMPORT_REJECTION_DETAILS
    {
        return Err(invalid(
            "rejection_detail_limit",
            format!("rejection details must be in 1..={DEFAULT_IMPORT_REJECTION_DETAILS}"),
        ));
    }
    Ok(())
}

pub(super) fn validate_limits(rows: u64, bytes: u64, batch_rows: usize) -> Result<()> {
    if rows == 0 || rows > MAX_TRANSFER_ROWS {
        return Err(invalid(
            "max_rows",
            format!("row limit must be in 1..={MAX_TRANSFER_ROWS}"),
        ));
    }
    if bytes == 0 || bytes > MAX_TRANSFER_FILE_BYTES {
        return Err(invalid(
            "max_bytes",
            format!("byte limit must be in 1..={MAX_TRANSFER_FILE_BYTES}"),
        ));
    }
    if batch_rows == 0 || batch_rows > MAX_TRANSFER_BATCH_ROWS {
        return Err(invalid(
            "batch_rows",
            format!("batch rows must be in 1..={MAX_TRANSFER_BATCH_ROWS}"),
        ));
    }
    Ok(())
}

/// Checks rows of a projected batch against the reviewed `schema`. The batch
/// itself has every top-level column nullable (see `ImportProjector`), so null
/// violations are found here and reported per row instead of failing the whole
/// batch.
///
/// Runs column-first: clean non-nullable columns (`null_count() == 0`) and
/// vector columns whose flat float slices are all finite are cleared in a
/// single pass with zero per-row allocations. Only columns that actually
/// contain a violation are visited row-by-row to emit exact row-ordered
/// rejections.
///
/// `cell_errors` holds the cells that could not be read, by row of the batch
/// this one starts at row `cell_offset` of. Their rows are rejected first,
/// with the reading error rather than as a null.
#[allow(clippy::too_many_arguments)]
pub(super) fn validate_import_rows(
    batch: &RecordBatch,
    schema: &Schema,
    cell_errors: &CellErrors,
    cell_offset: usize,
    first_row: u64,
    policy: RejectionPolicy,
    detail_limit: usize,
    log: &mut RejectionLog<'_>,
) -> Result<Option<BatchValidation>> {
    let num_rows = batch.num_rows();
    if num_rows == 0 {
        return Ok(Some(BatchValidation::AllValid));
    }

    // Fast column-first pre-scan: identify only the columns that have at least
    // one null violation or non-finite vector element.
    let mut failing_columns = Vec::new();
    for (col_idx, (field, array)) in schema.fields().iter().zip(batch.columns()).enumerate() {
        let has_null_violation = !field.is_nullable() && array.null_count() > 0;
        let vector_validator = ColumnVectorValidator::build(field, array.as_ref())?;
        let has_vector_violation = vector_validator
            .as_ref()
            .is_some_and(ColumnVectorValidator::has_any_violation);
        if has_null_violation || has_vector_violation {
            failing_columns.push((col_idx, field, array.as_ref(), vector_validator));
        }
    }

    let has_cell_errors = cell_errors
        .range(cell_offset..cell_offset + num_rows)
        .next()
        .is_some();
    if failing_columns.is_empty() && !has_cell_errors {
        return Ok(Some(BatchValidation::AllValid));
    }

    let mut valid = vec![true; num_rows];
    let mut valid_count = num_rows;
    let mut rejected_any = false;
    for (row, row_is_valid) in valid.iter_mut().enumerate() {
        let mut rejection = cell_errors
            .get(&(cell_offset + row))
            .map(|error| (error.column.clone(), error.reason, error.message.clone()));
        for &(_, field, array, ref vector_validator) in &failing_columns {
            if rejection.is_some() {
                break;
            }
            if !field.is_nullable() && array.is_null(row) {
                rejection = Some((
                    field.name().clone(),
                    RejectionReason::NullViolation,
                    "null is not allowed by the reviewed schema".to_owned(),
                ));
                break;
            }
            if !array.is_null(row)
                && let Some(validator) = vector_validator
                && let Some((reason, message)) = validator.check_row(row)
            {
                rejection = Some((field.name().clone(), reason, message));
                break;
            }
        }
        if let Some((column, reason, message)) = rejection {
            rejected_any = true;
            *log.rejected_rows += 1;
            let entry = ImportRejection {
                row: first_row + row as u64,
                column: Some(column),
                reason,
                message,
            };
            if policy == RejectionPolicy::RejectImport {
                log.push(detail_limit, entry);
                return Ok(None);
            }
            *row_is_valid = false;
            valid_count -= 1;
            log.push(detail_limit, entry);
        }
    }
    if rejected_any && let Some(quarantined) = log.quarantined_rows.as_deref_mut() {
        *quarantined = *log.rejected_rows;
    }
    if valid_count == num_rows {
        Ok(Some(BatchValidation::AllValid))
    } else if valid_count == 0 {
        Ok(Some(BatchValidation::NoneValid))
    } else {
        Ok(Some(BatchValidation::Partial(BooleanArray::from(valid))))
    }
}

enum FloatSlice<'a> {
    F16(&'a Float16Array),
    F32(&'a Float32Array),
    F64(&'a Float64Array),
    Other,
}

enum ColumnVectorValidator<'a> {
    FixedVector {
        vectors: &'a FixedSizeListArray,
        expected_dim: i32,
        actual_dim: i32,
        floats: FloatSlice<'a>,
    },
    Struct {
        struct_array: &'a StructArray,
        children: Vec<(String, ColumnVectorValidator<'a>)>,
    },
}

impl<'a> ColumnVectorValidator<'a> {
    fn build(field: &Field, array: &'a dyn Array) -> Result<Option<Self>> {
        match field.data_type() {
            DataType::FixedSizeList(_, dimensions) => {
                let vectors = array
                    .as_any()
                    .downcast_ref::<FixedSizeListArray>()
                    .ok_or_else(|| {
                        invalid("schema", "fixed-size vector has an incompatible array")
                    })?;
                let values = vectors.values();
                let floats = if let Some(arr) = values.as_any().downcast_ref::<Float32Array>() {
                    FloatSlice::F32(arr)
                } else if let Some(arr) = values.as_any().downcast_ref::<Float64Array>() {
                    FloatSlice::F64(arr)
                } else if let Some(arr) = values.as_any().downcast_ref::<Float16Array>() {
                    FloatSlice::F16(arr)
                } else {
                    FloatSlice::Other
                };
                Ok(Some(Self::FixedVector {
                    vectors,
                    expected_dim: *dimensions,
                    actual_dim: vectors.value_length(),
                    floats,
                }))
            }
            DataType::Struct(children) => {
                let struct_array = array
                    .as_any()
                    .downcast_ref::<StructArray>()
                    .ok_or_else(|| invalid("schema", "struct field has an incompatible array"))?;
                let mut child_validators = Vec::new();
                for (child, col) in children.iter().zip(struct_array.columns()) {
                    if let Some(validator) = Self::build(child, col.as_ref())? {
                        child_validators.push((child.name().clone(), validator));
                    }
                }
                if child_validators.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(Self::Struct {
                        struct_array,
                        children: child_validators,
                    }))
                }
            }
            _ => Ok(None),
        }
    }

    fn has_any_violation(&self) -> bool {
        match self {
            Self::FixedVector {
                vectors,
                expected_dim,
                actual_dim,
                floats,
            } => {
                let len = vectors.len();
                if len == 0 || vectors.null_count() == len {
                    return false;
                }
                if actual_dim != expected_dim {
                    return true;
                }
                let dim = usize::try_from(*actual_dim).unwrap_or(0);
                if dim == 0 {
                    return false;
                }
                let base_offset = vectors.offset() * dim;
                let total_elems = len * dim;
                // Contiguous SIMD-friendly scan when neither the list nor its values have nulls.
                if vectors.null_count() == 0 {
                    match floats {
                        FloatSlice::F32(arr) if arr.null_count() == 0 => {
                            let slice = &arr.values()[base_offset..base_offset + total_elems];
                            return slice.iter().any(|v| !v.is_finite());
                        }
                        FloatSlice::F64(arr) if arr.null_count() == 0 => {
                            let slice = &arr.values()[base_offset..base_offset + total_elems];
                            return slice.iter().any(|v| !v.is_finite());
                        }
                        FloatSlice::F16(arr) if arr.null_count() == 0 => {
                            let slice = &arr.values()[base_offset..base_offset + total_elems];
                            return slice.iter().any(|v| !v.to_f32().is_finite());
                        }
                        FloatSlice::Other => return false,
                        _ => {}
                    }
                }
                (0..len).any(|row| !vectors.is_null(row) && self.check_row(row).is_some())
            }
            Self::Struct {
                struct_array,
                children,
            } => {
                if struct_array.null_count() == struct_array.len() {
                    return false;
                }
                children.iter().any(|(_, child)| child.has_any_violation())
            }
        }
    }

    fn check_row(&self, row: usize) -> Option<(RejectionReason, String)> {
        match self {
            Self::FixedVector {
                vectors,
                expected_dim,
                actual_dim,
                floats,
            } => {
                if vectors.is_null(row) {
                    return None;
                }
                if actual_dim != expected_dim {
                    return Some((
                        RejectionReason::VectorDimension,
                        format!(
                            "vector dimension {actual_dim} does not match reviewed dimension {expected_dim}"
                        ),
                    ));
                }
                let dim = usize::try_from(*actual_dim).unwrap_or(0);
                let start = (vectors.offset() + row) * dim;
                let non_finite = match floats {
                    FloatSlice::F32(arr) => {
                        if arr.null_count() == 0 {
                            arr.values()[start..start + dim]
                                .iter()
                                .position(|v| !v.is_finite())
                        } else {
                            (0..dim).find(|&i| {
                                let idx = start + i;
                                arr.is_valid(idx) && !arr.value(idx).is_finite()
                            })
                        }
                    }
                    FloatSlice::F64(arr) => {
                        if arr.null_count() == 0 {
                            arr.values()[start..start + dim]
                                .iter()
                                .position(|v| !v.is_finite())
                        } else {
                            (0..dim).find(|&i| {
                                let idx = start + i;
                                arr.is_valid(idx) && !arr.value(idx).is_finite()
                            })
                        }
                    }
                    FloatSlice::F16(arr) => {
                        if arr.null_count() == 0 {
                            arr.values()[start..start + dim]
                                .iter()
                                .position(|v| !v.to_f32().is_finite())
                        } else {
                            (0..dim).find(|&i| {
                                let idx = start + i;
                                arr.is_valid(idx) && !arr.value(idx).to_f32().is_finite()
                            })
                        }
                    }
                    FloatSlice::Other => None,
                };
                non_finite.map(|index| {
                    (
                        RejectionReason::NonFiniteVector,
                        format!("vector component {index} is not finite"),
                    )
                })
            }
            Self::Struct {
                struct_array,
                children,
            } => {
                if struct_array.is_null(row) {
                    return None;
                }
                for (name, child) in children {
                    if let Some((reason, message)) = child.check_row(row) {
                        return Some((reason, format!("{name}: {message}")));
                    }
                }
                None
            }
        }
    }
}

/// Keeps the valid rows and labels them with the reviewed `schema`, whose
/// non-nullable columns they now satisfy.
pub(super) fn filter_valid_rows(
    batch: &RecordBatch,
    validation: BatchValidation,
    schema: &SchemaRef,
) -> Result<RecordBatch> {
    match validation {
        BatchValidation::AllValid => RecordBatch::try_new(schema.clone(), batch.columns().to_vec())
            .map_err(arrow_error("construct reviewed import batch")),
        BatchValidation::NoneValid => Ok(RecordBatch::new_empty(schema.clone())),
        BatchValidation::Partial(mask) => {
            let filtered = arrow::compute::filter_record_batch(batch, &mask)
                .map_err(arrow_error("quarantine rejected rows"))?;
            RecordBatch::try_new(schema.clone(), filtered.columns().to_vec())
                .map_err(arrow_error("construct quarantined import batch"))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_array::{
        Array, ArrayRef, FixedSizeListArray, Float32Array, RecordBatch, StructArray,
    };
    use arrow_schema::{DataType, Field, Fields, Schema};

    use super::{CellErrors, RejectionLog, validate_import_rows};
    use crate::transfer::import::{RejectionPolicy, RejectionReason};

    #[test]
    fn nested_struct_vector_dimension_mismatch_reports_vector_dimension_reason() {
        let actual_vec_field = Field::new(
            "emb",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 2),
            true,
        );
        let expected_vec_field = Field::new(
            "emb",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 4),
            true,
        );
        let vectors = FixedSizeListArray::try_new(
            Arc::new(Field::new("item", DataType::Float32, true)),
            2,
            Arc::new(Float32Array::from(vec![1.0, 2.0])),
            None,
        )
        .unwrap();
        let struct_array = StructArray::new(
            Fields::from(vec![actual_vec_field]),
            vec![Arc::new(vectors) as ArrayRef],
            None,
        );
        let batch_schema = Arc::new(Schema::new(vec![Field::new(
            "meta",
            struct_array.data_type().clone(),
            true,
        )]));
        let reviewed_schema = Arc::new(Schema::new(vec![Field::new(
            "meta",
            DataType::Struct(Fields::from(vec![expected_vec_field])),
            true,
        )]));
        let batch = RecordBatch::try_new(batch_schema, vec![Arc::new(struct_array)]).unwrap();

        let mut rejected_rows = 0;
        let mut details = Vec::new();
        let mut truncated = false;
        let mut log = RejectionLog {
            rejected_rows: &mut rejected_rows,
            quarantined_rows: None,
            rejections: &mut details,
            truncated: &mut truncated,
        };
        let outcome = validate_import_rows(
            &batch,
            &reviewed_schema,
            &Default::default(),
            0,
            0,
            RejectionPolicy::RejectImport,
            10,
            &mut log,
        )
        .unwrap();
        assert!(outcome.is_none());
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].reason, RejectionReason::VectorDimension);
    }

    /// Cell errors are counted from the start of the projected batch, so a
    /// later slice of it must look them up at its own offset.
    #[test]
    fn cell_errors_reject_the_right_row_of_a_later_slice() {
        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int32, true)]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(arrow_array::Int32Array::from(vec![7, 8, 9])) as ArrayRef],
        )
        .unwrap();
        let error = |message: &str| crate::transfer::csv_nested::CellError {
            column: "v".to_owned(),
            reason: RejectionReason::InvalidValue,
            message: message.to_owned(),
        };
        // Rows 2 to 4 of the parent batch: only the error at 3 is in range.
        let errors = CellErrors::from([(1, error("before")), (3, error("inside"))]);
        let mut rejected_rows = 0;
        let mut details = Vec::new();
        let mut truncated = false;
        let mut log = RejectionLog {
            rejected_rows: &mut rejected_rows,
            quarantined_rows: None,
            rejections: &mut details,
            truncated: &mut truncated,
        };
        validate_import_rows(
            &batch,
            &schema,
            &errors,
            2,
            102,
            RejectionPolicy::QuarantineRows,
            10,
            &mut log,
        )
        .unwrap();
        assert_eq!(rejected_rows, 1);
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].message, "inside");
        assert_eq!(details[0].row, 103);
    }
}
