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

pub(crate) fn validate_search(request: &SearchRequest) -> Result<()> {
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
    if request.vector.is_empty() {
        return Err(LanceError::invalid_input(
            "vector",
            "query vector must not be empty",
        ));
    }
    if let Some((index, _)) = request
        .vector
        .iter()
        .enumerate()
        .find(|(_, value)| !value.is_finite())
    {
        return Err(LanceError::NonFiniteVector { index });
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

pub(super) fn validate_vector_column(schema: &ArrowSchema, request: &SearchRequest) -> Result<()> {
    let field = schema
        .field_with_name(&request.vector_column)
        .map_err(|_| LanceError::UnknownColumn {
            table: request.table.clone(),
            column: request.vector_column.clone(),
        })?;
    let DataType::FixedSizeList(element, dimensions) = field.data_type() else {
        return Err(LanceError::unsupported(
            "vector search",
            "the selected column is not a fixed-size vector",
        ));
    };
    if element.data_type() != &DataType::Float32 {
        return Err(LanceError::unsupported(
            "vector search",
            format!(
                "only Float32 vectors are supported; `{}` contains {}",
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
    if request.vector.len() != expected {
        return Err(LanceError::VectorDimension {
            column: request.vector_column.clone(),
            expected,
            actual: request.vector.len(),
        });
    }
    Ok(())
}
