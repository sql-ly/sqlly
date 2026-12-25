//! Request validation for scans, pages, projections and vector searches, run
//! before the engine is touched.

use super::*;

pub(super) fn validate_page(request: &TablePageRequest) -> Result<()> {
    if request.limit == 0 || request.limit > MAX_TABLE_PAGE_SIZE {
        return Err(LanceError::invalid_input(
            "limit",
            format!("table page size must be in 1..={MAX_TABLE_PAGE_SIZE}"),
        ));
    }
    if request
        .start_after
        .as_ref()
        .is_some_and(|cursor| cursor.is_empty())
    {
        return Err(LanceError::invalid_input(
            "start_after",
            "cursor must not be empty",
        ));
    }
    Ok(())
}

pub(crate) fn validate_table_name(table: &str) -> Result<()> {
    if table.is_empty() || table == "." || table == ".." || table.contains(['/', '\\', '\0']) {
        return Err(LanceError::invalid_input(
            "table",
            "table names must be nonempty local identifiers without path separators",
        ));
    }
    Ok(())
}

pub(crate) fn validate_scan(request: &ScanRequest) -> Result<()> {
    validate_table_name(&request.table)?;
    if request.version == Some(0) {
        return Err(LanceError::invalid_input(
            "version",
            "dataset versions start at 1",
        ));
    }
    if request.limit == 0 || request.limit > MAX_SCAN_LIMIT {
        return Err(LanceError::invalid_input(
            "limit",
            format!("scan limit must be in 1..={MAX_SCAN_LIMIT}"),
        ));
    }
    validate_projection(&request.projection)
}

pub(crate) fn validate_projection(projection: &[String]) -> Result<()> {
    let mut names = HashSet::new();
    for name in projection {
        if name.is_empty() {
            return Err(LanceError::invalid_input(
                "projection",
                "column names must not be empty",
            ));
        }
        if !names.insert(name) {
            return Err(LanceError::invalid_input(
                "projection",
                format!("duplicate projected column `{name}`"),
            ));
        }
    }
    Ok(())
}

pub fn validate_search(request: &SearchRequest) -> Result<()> {
    validate_table_name(&request.table)?;
    if request.version == Some(0) {
        return Err(LanceError::invalid_input(
            "version",
            "dataset versions start at 1",
        ));
    }
    if request.vector_column.is_empty() {
        return Err(LanceError::invalid_input(
            "vector_column",
            "vector column must not be empty",
        ));
    }
    if request.k == 0 || request.k > MAX_SEARCH_K {
        return Err(LanceError::invalid_input(
            "k",
            format!("K must be in 1..={MAX_SEARCH_K}"),
        ));
    }
    for (parameter, value) in [
        ("nprobes", request.nprobes),
        ("refine_factor", request.refine_factor),
        ("ef", request.ef),
    ] {
        if value == Some(0) {
            return Err(LanceError::invalid_input(
                parameter,
                "value must be greater than zero",
            ));
        }
        if request.mode == SearchMode::Exact && value.is_some() {
            return Err(LanceError::invalid_input(
                parameter,
                "ANN tuning is only valid for approximate search",
            ));
        }
    }
    if request.mode == SearchMode::Exact && request.fast_search {
        return Err(LanceError::invalid_input(
            "fast_search",
            "fast_search is only valid for approximate search",
        ));
    }
    if let Some((lower, upper)) = request.distance_range {
        if lower.is_none() && upper.is_none() {
            return Err(LanceError::invalid_input(
                "distance_range",
                "at least one distance bound must be provided",
            ));
        }
        if let Some(lo) = lower
            && !lo.is_finite()
        {
            return Err(LanceError::invalid_input(
                "distance_range",
                "lower distance bound must be finite",
            ));
        }
        if let Some(hi) = upper
            && !hi.is_finite()
        {
            return Err(LanceError::invalid_input(
                "distance_range",
                "upper distance bound must be finite",
            ));
        }
        if let (Some(lo), Some(hi)) = (lower, upper)
            && lo > hi
        {
            return Err(LanceError::invalid_input(
                "distance_range",
                "lower distance bound must not exceed upper bound",
            ));
        }
    }
    let has_f32 = !request.vector.is_empty();
    let has_f64 = request.vector_f64.is_some();
    let has_binary = request.binary_vector.is_some();
    let has_multi = request.multi_vector.is_some();
    let payload_count = usize::from(has_f32)
        + usize::from(has_f64)
        + usize::from(has_binary)
        + usize::from(has_multi);
    if payload_count == 0 {
        return Err(LanceError::invalid_input(
            "vector",
            "query vector must not be empty",
        ));
    }
    if payload_count > 1 {
        return Err(LanceError::invalid_input(
            "vector",
            "specify only one of vector, vector_f64, binary_vector, or multi_vector",
        ));
    }
    if has_f32
        && let Some((index, _)) = request
            .vector
            .iter()
            .enumerate()
            .find(|(_, value)| !value.is_finite())
    {
        return Err(LanceError::NonFiniteVector { index });
    }
    if let Some(vec64) = &request.vector_f64 {
        if vec64.is_empty() {
            return Err(LanceError::invalid_input(
                "vector_f64",
                "Float64 query vector must not be empty",
            ));
        }
        if let Some((index, _)) = vec64
            .iter()
            .enumerate()
            .find(|(_, value)| !value.is_finite())
        {
            return Err(LanceError::NonFiniteVector { index });
        }
    }
    if let Some(bytes) = &request.binary_vector
        && bytes.is_empty()
    {
        return Err(LanceError::invalid_input(
            "binary_vector",
            "binary query vector must not be empty",
        ));
    }
    if let Some(vecs) = &request.multi_vector {
        if vecs.is_empty() {
            return Err(LanceError::invalid_input(
                "multi_vector",
                "multi-vector query must contain at least one vector",
            ));
        }
        let expected_dim = vecs[0].len();
        if expected_dim == 0 {
            return Err(LanceError::invalid_input(
                "multi_vector",
                "multi-vector sub-vectors must not be empty",
            ));
        }
        for (sub_idx, sub) in vecs.iter().enumerate() {
            if sub.len() != expected_dim {
                return Err(LanceError::invalid_input(
                    "multi_vector",
                    format!(
                        "multi-vector sub-vector {sub_idx} has dimension {}, expected {expected_dim}",
                        sub.len()
                    ),
                ));
            }
            if let Some((index, _)) = sub.iter().enumerate().find(|(_, value)| !value.is_finite()) {
                return Err(LanceError::NonFiniteVector { index });
            }
        }
    }
    if request
        .filter
        .as_ref()
        .is_some_and(|filter| filter.trim().is_empty() || filter.len() > MAX_SQL_BYTES)
    {
        return Err(LanceError::invalid_input(
            "filter",
            "filter must be nonempty and within the SQL byte limit",
        ));
    }
    validate_projection(&request.projection)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValidatedVectorTarget {
    pub kind: VectorColumnKind,
    pub element_type: DataType,
    pub dimensions: usize,
    pub is_large_list: bool,
}

fn lookup_field_by_path<'a>(
    schema: &'a ArrowSchema,
    path: &str,
) -> Option<&'a arrow_schema::Field> {
    if let Ok(field) = schema.field_with_name(path) {
        return Some(field);
    }
    let mut parts = path.split('.');
    let first = parts.next()?;
    let mut current = schema.field_with_name(first).ok()?;
    for segment in parts {
        let DataType::Struct(children) = current.data_type() else {
            return None;
        };
        current = children.iter().find(|child| child.name() == segment)?;
    }
    Some(current)
}

pub(crate) fn validate_vector_column(schema: &ArrowSchema, request: &SearchRequest) -> Result<()> {
    inspect_vector_column(schema, request).map(|_| ())
}

pub(crate) fn inspect_vector_column(
    schema: &ArrowSchema,
    request: &SearchRequest,
) -> Result<ValidatedVectorTarget> {
    let field = lookup_field_by_path(schema, &request.vector_column).ok_or_else(|| {
        LanceError::UnknownColumn {
            table: request.table.clone(),
            column: request.vector_column.clone(),
        }
    })?;
    match field.data_type() {
        DataType::FixedSizeList(element, dimensions) => {
            let expected = usize::try_from(*dimensions).map_err(|_| {
                LanceError::invalid_input("vector_column", "declared dimension is negative")
            })?;
            if expected == 0 {
                return Err(LanceError::invalid_input(
                    "vector_column",
                    "declared dimension is zero",
                ));
            }
            match element.data_type() {
                DataType::Float16 | DataType::Float32 | DataType::Float64 => {
                    if request.metric == DistanceMetric::Hamming {
                        return Err(LanceError::unsupported(
                            "vector search",
                            format!(
                                "Hamming distance is only supported on UInt8 binary vectors; `{}` contains {}",
                                request.vector_column,
                                element.data_type()
                            ),
                        ));
                    }
                    if request.binary_vector.is_some() || request.multi_vector.is_some() {
                        return Err(LanceError::invalid_input(
                            "vector",
                            "float vector columns require a single float query vector",
                        ));
                    }
                    let actual = request
                        .vector_f64
                        .as_ref()
                        .map_or(request.vector.len(), Vec::len);
                    if actual != expected {
                        return Err(LanceError::VectorDimension {
                            column: request.vector_column.clone(),
                            expected,
                            actual,
                        });
                    }
                    let kind = match element.data_type() {
                        DataType::Float16 => VectorColumnKind::Float16,
                        DataType::Float32 => VectorColumnKind::Float32,
                        DataType::Float64 => VectorColumnKind::Float64,
                        _ => unreachable!(),
                    };
                    Ok(ValidatedVectorTarget {
                        kind,
                        element_type: element.data_type().clone(),
                        dimensions: expected,
                        is_large_list: false,
                    })
                }
                DataType::UInt8 => {
                    if request.metric != DistanceMetric::Hamming {
                        return Err(LanceError::unsupported(
                            "vector search",
                            format!(
                                "binary UInt8 vector column `{}` requires DistanceMetric::Hamming",
                                request.vector_column
                            ),
                        ));
                    }
                    if request.vector_f64.is_some() || request.multi_vector.is_some() {
                        return Err(LanceError::invalid_input(
                            "binary_vector",
                            "binary vector columns require binary_vector or byte-valued vector",
                        ));
                    }
                    if let Some(bytes) = &request.binary_vector {
                        if bytes.len() != expected {
                            return Err(LanceError::VectorDimension {
                                column: request.vector_column.clone(),
                                expected,
                                actual: bytes.len(),
                            });
                        }
                    } else {
                        if request.vector.len() != expected {
                            return Err(LanceError::VectorDimension {
                                column: request.vector_column.clone(),
                                expected,
                                actual: request.vector.len(),
                            });
                        }
                        if let Some((index, &val)) = request
                            .vector
                            .iter()
                            .enumerate()
                            .find(|(_, v)| !(0.0..=255.0).contains(*v) || v.fract() != 0.0)
                        {
                            return Err(LanceError::invalid_input(
                                "vector",
                                format!(
                                    "binary query vector element at index {index} ({val}) must be an integer in 0..=255"
                                ),
                            ));
                        }
                    }
                    Ok(ValidatedVectorTarget {
                        kind: VectorColumnKind::Binary,
                        element_type: DataType::UInt8,
                        dimensions: expected,
                        is_large_list: false,
                    })
                }
                other => Err(LanceError::unsupported(
                    "vector search",
                    format!(
                        "unsupported vector element type for `{}`: {other}",
                        request.vector_column
                    ),
                )),
            }
        }
        DataType::List(inner) | DataType::LargeList(inner) => {
            let is_large_list = matches!(field.data_type(), DataType::LargeList(_));
            let DataType::FixedSizeList(element, dimensions) = inner.data_type() else {
                return Err(LanceError::unsupported(
                    "vector search",
                    "the selected list column is not a multi-vector of fixed-size vectors",
                ));
            };
            if !matches!(
                element.data_type(),
                DataType::Float16 | DataType::Float32 | DataType::Float64
            ) {
                return Err(LanceError::unsupported(
                    "vector search",
                    format!(
                        "multi-vector column `{}` has unsupported element type {}",
                        request.vector_column,
                        element.data_type()
                    ),
                ));
            }
            let expected = usize::try_from(*dimensions).map_err(|_| {
                LanceError::invalid_input("vector_column", "declared dimension is negative")
            })?;
            if expected == 0 {
                return Err(LanceError::invalid_input(
                    "vector_column",
                    "declared dimension is zero",
                ));
            }
            if request.metric == DistanceMetric::Hamming {
                return Err(LanceError::unsupported(
                    "vector search",
                    "Hamming distance is not supported on float multi-vector columns",
                ));
            }
            if request.binary_vector.is_some() {
                return Err(LanceError::invalid_input(
                    "multi_vector",
                    "multi-vector columns require multi_vector or float query vectors",
                ));
            }
            if is_large_list && request.mode == SearchMode::Approximate {
                return Err(LanceError::unsupported(
                    "vector search",
                    "approximate ANN search is not supported on LargeList multi-vector columns; use SearchMode::Exact",
                ));
            }
            let actual = if let Some(vecs) = &request.multi_vector {
                vecs[0].len()
            } else if let Some(vec64) = &request.vector_f64 {
                vec64.len()
            } else {
                request.vector.len()
            };
            if actual != expected {
                return Err(LanceError::VectorDimension {
                    column: request.vector_column.clone(),
                    expected,
                    actual,
                });
            }
            Ok(ValidatedVectorTarget {
                kind: VectorColumnKind::MultiVector,
                element_type: element.data_type().clone(),
                dimensions: expected,
                is_large_list,
            })
        }
        _ => Err(LanceError::unsupported(
            "vector search",
            "the selected column is not a fixed-size vector or multi-vector",
        )),
    }
}
