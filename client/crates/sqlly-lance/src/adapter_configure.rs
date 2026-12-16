//! Applies a validated scan or search request to the raw Lance scanner or the
//! embedded LanceDB query, and maps metrics, execution modes and vector columns.

use super::*;

pub(crate) fn configure_raw_scan(
    scanner: &mut lance::dataset::scanner::Scanner,
    request: &ScanRequest,
) -> Result<()> {
    if !request.projection.is_empty() {
        scanner
            .project(&request.projection)
            .map_err(LanceError::lance("project scan columns"))?;
    }
    scanner
        .limit(
            Some(
                i64::try_from(request.limit)
                    .map_err(|_| LanceError::invalid_input("limit", "value exceeds i64"))?,
            ),
            Some(
                i64::try_from(request.offset)
                    .map_err(|_| LanceError::invalid_input("offset", "value exceeds i64"))?,
            ),
        )
        .map_err(LanceError::lance("bound scan"))?;
    Ok(())
}

pub(crate) fn embedded_scan_query(table: &Table, request: &ScanRequest) -> lancedb::query::Query {
    let mut query = table.query().limit(request.limit).offset(request.offset);
    if !request.projection.is_empty() {
        query = query.select(Select::Columns(request.projection.clone()));
    }
    query
}

pub(crate) fn configure_raw_search(
    scanner: &mut lance::dataset::scanner::Scanner,
    request: &SearchRequest,
    include_row_id: bool,
) -> Result<()> {
    let vector = Float32Array::from(request.vector.clone());
    scanner
        .nearest(&request.vector_column, &vector, request.k)
        .map_err(LanceError::lance("configure vector search"))?;
    scanner.distance_metric(raw_metric(request.metric));
    scanner.use_index(request.mode == SearchMode::Approximate);
    if let Some(nprobes) = request.nprobes {
        scanner.nprobes(nprobes as usize);
    }
    if let Some(refine_factor) = request.refine_factor {
        scanner.refine(refine_factor);
    }
    scanner.prefilter(request.prefilter);
    if let Some(filter) = &request.filter {
        scanner
            .filter(filter)
            .map_err(LanceError::lance("configure search filter"))?;
    }
    if !request.projection.is_empty() {
        scanner
            .project(&request.projection)
            .map_err(LanceError::lance("project search columns"))?;
    }
    if include_row_id {
        scanner.with_row_id();
    }
    scanner
        .limit(Some(request.k as i64), None)
        .map_err(LanceError::lance("bound vector search"))?;
    Ok(())
}

pub(crate) fn configure_embedded_search(
    table: &Table,
    request: &SearchRequest,
    include_row_id: bool,
) -> Result<lancedb::query::VectorQuery> {
    let mut query = table
        .query()
        .nearest_to(request.vector.clone())
        .map_err(LanceError::lancedb("configure vector input"))?
        .column(&request.vector_column)
        .distance_type(embedded_metric(request.metric))
        .limit(request.k)
        .select(if request.projection.is_empty() {
            Select::All
        } else {
            Select::Columns(request.projection.clone())
        });
    if request.mode == SearchMode::Exact {
        query = query.bypass_vector_index();
    }
    if let Some(nprobes) = request.nprobes {
        query = query
            .nprobes(nprobes as usize)
            .map_err(LanceError::lancedb("configure nprobes"))?;
    }
    if let Some(refine_factor) = request.refine_factor {
        query = query.refine_factor(refine_factor);
    }
    if include_row_id {
        query = query.with_row_id();
    }
    if let Some(filter) = &request.filter {
        query = query.only_if(filter);
    }
    if !request.prefilter {
        query = query.postfilter();
    }
    Ok(query)
}

pub(super) fn raw_metric(metric: DistanceMetric) -> MetricType {
    match metric {
        DistanceMetric::L2 => MetricType::L2,
        DistanceMetric::Cosine => MetricType::Cosine,
        DistanceMetric::Dot => MetricType::Dot,
    }
}

pub(super) fn embedded_metric(metric: DistanceMetric) -> LanceDbDistanceType {
    match metric {
        DistanceMetric::L2 => LanceDbDistanceType::L2,
        DistanceMetric::Cosine => LanceDbDistanceType::Cosine,
        DistanceMetric::Dot => LanceDbDistanceType::Dot,
    }
}

pub(super) fn search_execution(mode: SearchMode, plan: Option<&str>) -> SearchExecution {
    if mode == SearchMode::Exact {
        return SearchExecution::Exact;
    }
    let Some(plan) = plan else {
        return SearchExecution::Unknown;
    };
    if plan.contains("ANNIvf") || plan.contains("VectorIndex") || plan.contains("KNNIndex") {
        SearchExecution::Ann
    } else if plan.contains("KNNVectorDistance")
        || plan.contains("KNNFlat")
        || plan.contains("FlatSearch")
        || plan.contains("FlatKNN")
    {
        SearchExecution::Exact
    } else {
        SearchExecution::Unknown
    }
}

pub(super) fn vector_candidates(schema: &ArrowSchema) -> Vec<VectorColumn> {
    let mut candidates = Vec::new();
    for field in schema.fields() {
        collect_vector_candidates(field, field.name().clone(), &mut candidates);
    }
    candidates
}

pub(super) fn collect_vector_candidates(
    field: &FieldRef,
    path: String,
    candidates: &mut Vec<VectorColumn>,
) {
    match field.data_type() {
        DataType::FixedSizeList(element, dimensions)
            if matches!(
                element.data_type(),
                DataType::Float16 | DataType::Float32 | DataType::Float64
            ) =>
        {
            if let Ok(dimensions) = usize::try_from(*dimensions) {
                candidates.push(VectorColumn {
                    path,
                    dimensions,
                    element_type: element.data_type().clone(),
                    nullable: field.is_nullable(),
                    metadata: field.metadata().clone(),
                });
            }
        }
        DataType::Struct(children) => {
            for child in children {
                collect_vector_candidates(child, format!("{path}.{}", child.name()), candidates);
            }
        }
        _ => {}
    }
}

pub(super) fn map_version(version: lance::dataset::Version) -> VersionMetadata {
    VersionMetadata {
        version: version.version,
        timestamp: version.timestamp,
        metadata: version.metadata,
        manifest_size: version.manifest_size,
    }
}
