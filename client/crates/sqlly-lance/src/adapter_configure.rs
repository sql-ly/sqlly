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
    let query_array = build_raw_query_array(request, None)?;
    apply_raw_search(scanner, query_array.as_ref(), request, include_row_id)
}

pub(crate) fn configure_raw_search_for_target(
    scanner: &mut lance::dataset::scanner::Scanner,
    target: &ValidatedVectorTarget,
    request: &SearchRequest,
    include_row_id: bool,
) -> Result<()> {
    let query_array = build_raw_query_array(request, Some(target))?;
    apply_raw_search(scanner, query_array.as_ref(), request, include_row_id)
}

fn build_raw_query_array(
    request: &SearchRequest,
    target: Option<&ValidatedVectorTarget>,
) -> Result<arrow_array::ArrayRef> {
    use arrow_array::{
        ArrayRef, FixedSizeListArray, Float16Array, Float64Array, UInt8Array, types::Float16Type,
    };
    use arrow_schema::Field;

    let target_element = target.map(|t| &t.element_type);
    let is_multi = target.is_some_and(|t| t.kind == VectorColumnKind::MultiVector)
        || request.multi_vector.is_some();

    if is_multi {
        let rows: Vec<Vec<f64>> = if let Some(vecs) = &request.multi_vector {
            vecs.iter()
                .map(|v| v.iter().map(|&x| f64::from(x)).collect())
                .collect()
        } else if let Some(vec64) = &request.vector_f64 {
            vec![vec64.clone()]
        } else {
            vec![request.vector.iter().map(|&x| f64::from(x)).collect()]
        };
        let dim = rows.first().map_or(0, Vec::len);
        let dim_i32 = i32::try_from(dim)
            .map_err(|_| LanceError::invalid_input("multi_vector", "dimension exceeds i32"))?;
        let element_type = target_element.unwrap_or(&DataType::Float32);
        let values: ArrayRef = match element_type {
            DataType::Float16 => {
                let flat: Vec<<Float16Type as arrow_array::ArrowPrimitiveType>::Native> = rows
                    .iter()
                    .flatten()
                    .map(|&v| <Float16Type as arrow_array::ArrowPrimitiveType>::Native::from_f64(v))
                    .collect();
                Arc::new(Float16Array::from(flat))
            }
            DataType::Float64 => {
                let flat: Vec<f64> = rows.iter().flatten().copied().collect();
                Arc::new(Float64Array::from(flat))
            }
            _ => {
                let flat: Vec<f32> = rows.iter().flatten().map(|&v| v as f32).collect();
                Arc::new(Float32Array::from(flat))
            }
        };
        let item_field = Arc::new(Field::new("item", values.data_type().clone(), true));
        let fsl = FixedSizeListArray::try_new(item_field, dim_i32, values, None)
            .map_err(LanceError::arrow("build multi-vector query array"))?;
        return Ok(Arc::new(fsl));
    }

    if target_element == Some(&DataType::UInt8)
        || request.binary_vector.is_some()
        || request.metric == DistanceMetric::Hamming
    {
        let bytes: Vec<u8> = if let Some(bytes) = &request.binary_vector {
            bytes.clone()
        } else {
            request.vector.iter().map(|&v| v as u8).collect()
        };
        return Ok(Arc::new(UInt8Array::from(bytes)));
    }

    match target_element {
        Some(DataType::Float16) => {
            let values: Vec<<Float16Type as arrow_array::ArrowPrimitiveType>::Native> =
                if let Some(vec64) = &request.vector_f64 {
                    vec64
                        .iter()
                        .map(|&v| {
                            <Float16Type as arrow_array::ArrowPrimitiveType>::Native::from_f64(v)
                        })
                        .collect()
                } else {
                    request
                        .vector
                        .iter()
                        .map(|&v| {
                            <Float16Type as arrow_array::ArrowPrimitiveType>::Native::from_f32(v)
                        })
                        .collect()
                };
            Ok(Arc::new(Float16Array::from(values)))
        }
        Some(DataType::Float64) => {
            let values: Vec<f64> = if let Some(vec64) = &request.vector_f64 {
                vec64.clone()
            } else {
                request.vector.iter().map(|&v| f64::from(v)).collect()
            };
            Ok(Arc::new(Float64Array::from(values)))
        }
        Some(DataType::Float32) => {
            let values: Vec<f32> = if let Some(vec64) = &request.vector_f64 {
                vec64.iter().map(|&v| v as f32).collect()
            } else {
                request.vector.clone()
            };
            Ok(Arc::new(Float32Array::from(values)))
        }
        _ => {
            if let Some(vec64) = &request.vector_f64 {
                Ok(Arc::new(Float64Array::from(vec64.clone())))
            } else {
                Ok(Arc::new(Float32Array::from(request.vector.clone())))
            }
        }
    }
}

fn apply_raw_search(
    scanner: &mut lance::dataset::scanner::Scanner,
    query_array: &dyn arrow_array::Array,
    request: &SearchRequest,
    include_row_id: bool,
) -> Result<()> {
    scanner
        .nearest(&request.vector_column, query_array, request.k)
        .map_err(LanceError::lance("configure vector search"))?;
    scanner.distance_metric(raw_metric(request.metric));
    scanner.use_index(request.mode == SearchMode::Approximate);
    if let Some(nprobes) = request.nprobes {
        scanner.nprobes(nprobes as usize);
    }
    if let Some(refine_factor) = request.refine_factor {
        scanner.refine(refine_factor);
    }
    if let Some(ef) = request.ef {
        scanner.ef(ef as usize);
    }
    if let Some((lower, upper)) = request.distance_range {
        scanner.distance_range(lower, upper);
    }
    if request.fast_search {
        scanner.fast_search();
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
    let mut query = if let Some(vecs) = &request.multi_vector {
        let mut q = table
            .query()
            .nearest_to(vecs[0].clone())
            .map_err(LanceError::lancedb("configure multi-vector input"))?;
        for extra in &vecs[1..] {
            q = q
                .add_query_vector(extra.clone())
                .map_err(LanceError::lancedb("add multi-vector query token"))?;
        }
        q
    } else if let Some(bytes) = &request.binary_vector {
        let as_f32: Vec<f32> = bytes.iter().map(|&b| f32::from(b)).collect();
        table
            .query()
            .nearest_to(as_f32)
            .map_err(LanceError::lancedb("configure binary vector input"))?
    } else if let Some(vec64) = &request.vector_f64 {
        table
            .query()
            .nearest_to(vec64.clone())
            .map_err(LanceError::lancedb("configure f64 vector input"))?
    } else {
        table
            .query()
            .nearest_to(request.vector.clone())
            .map_err(LanceError::lancedb("configure vector input"))?
    };
    query = query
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
    if let Some(ef) = request.ef {
        query = query.ef(ef as usize);
    }
    if let Some((lower, upper)) = request.distance_range {
        query = query.distance_range(lower, upper);
    }
    if request.fast_search {
        query = query.fast_search();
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
        DistanceMetric::Hamming => MetricType::Hamming,
    }
}

pub(super) fn embedded_metric(metric: DistanceMetric) -> LanceDbDistanceType {
    match metric {
        DistanceMetric::L2 => LanceDbDistanceType::L2,
        DistanceMetric::Cosine => LanceDbDistanceType::Cosine,
        DistanceMetric::Dot => LanceDbDistanceType::Dot,
        DistanceMetric::Hamming => LanceDbDistanceType::Hamming,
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
                DataType::Float16 | DataType::Float32 | DataType::Float64 | DataType::UInt8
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
        DataType::List(inner) | DataType::LargeList(inner) => {
            if let DataType::FixedSizeList(element, dimensions) = inner.data_type()
                && matches!(
                    element.data_type(),
                    DataType::Float16 | DataType::Float32 | DataType::Float64
                )
                && let Ok(dimensions) = usize::try_from(*dimensions)
            {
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

pub(crate) fn build_raw_index_params(
    spec: &crate::ddl::IndexBuildSpec,
) -> Result<(lance_index::IndexType, Box<dyn lance::index::IndexParams>)> {
    use crate::ddl::IndexBuildSpec;
    use lance::index::vector::VectorIndexParams;
    use lance_index::IndexType;
    use lance_index::scalar::{BuiltinIndexType, ScalarIndexParams};
    use lance_index::vector::hnsw::builder::HnswBuildParams;
    use lance_index::vector::ivf::IvfBuildParams;
    use lance_index::vector::pq::PQBuildParams;
    use lance_index::vector::sq::builder::SQBuildParams;
    use lancedb::index::scalar::FtsIndexBuilder;

    crate::ddl::validate_index_spec(spec)?;

    Ok(match spec {
        IndexBuildSpec::IvfFlat {
            num_partitions,
            metric,
        } => {
            let ivf = IvfBuildParams::new(*num_partitions as usize);
            (
                IndexType::Vector,
                Box::new(VectorIndexParams::with_ivf_flat_params(
                    raw_metric(*metric),
                    ivf,
                )),
            )
        }
        IndexBuildSpec::IvfPq {
            num_partitions,
            num_sub_vectors,
            num_bits,
            metric,
        } => {
            let ivf = IvfBuildParams::new(*num_partitions as usize);
            let pq = PQBuildParams::new(*num_sub_vectors as usize, *num_bits as usize);
            (
                IndexType::Vector,
                Box::new(VectorIndexParams::with_ivf_pq_params(
                    raw_metric(*metric),
                    ivf,
                    pq,
                )),
            )
        }
        IndexBuildSpec::IvfSq {
            num_partitions,
            metric,
        } => {
            let ivf = IvfBuildParams::new(*num_partitions as usize);
            let sq = SQBuildParams::default();
            (
                IndexType::Vector,
                Box::new(VectorIndexParams::with_ivf_sq_params(
                    raw_metric(*metric),
                    ivf,
                    sq,
                )),
            )
        }
        IndexBuildSpec::IvfHnswSq {
            num_partitions,
            m,
            ef_construction,
            metric,
        } => {
            let ivf = IvfBuildParams::new(*num_partitions as usize);
            let hnsw = HnswBuildParams::default()
                .num_edges(*m as usize)
                .ef_construction(*ef_construction as usize);
            let sq = SQBuildParams::default();
            (
                IndexType::Vector,
                Box::new(VectorIndexParams::with_ivf_hnsw_sq_params(
                    raw_metric(*metric),
                    ivf,
                    hnsw,
                    sq,
                )),
            )
        }
        IndexBuildSpec::IvfHnswPq {
            num_partitions,
            num_sub_vectors,
            m,
            ef_construction,
            metric,
        } => {
            let ivf = IvfBuildParams::new(*num_partitions as usize);
            let hnsw = HnswBuildParams::default()
                .num_edges(*m as usize)
                .ef_construction(*ef_construction as usize);
            let pq = PQBuildParams::new(*num_sub_vectors as usize, 8);
            (
                IndexType::Vector,
                Box::new(VectorIndexParams::with_ivf_hnsw_pq_params(
                    raw_metric(*metric),
                    ivf,
                    hnsw,
                    pq,
                )),
            )
        }
        IndexBuildSpec::BTree => (
            IndexType::BTree,
            Box::new(ScalarIndexParams::for_builtin(BuiltinIndexType::BTree)),
        ),
        IndexBuildSpec::Bitmap => (
            IndexType::Bitmap,
            Box::new(ScalarIndexParams::for_builtin(BuiltinIndexType::Bitmap)),
        ),
        IndexBuildSpec::LabelList => (
            IndexType::LabelList,
            Box::new(ScalarIndexParams::for_builtin(BuiltinIndexType::LabelList)),
        ),
        IndexBuildSpec::FullText => (IndexType::Inverted, Box::new(FtsIndexBuilder::default())),
        IndexBuildSpec::FullTextConfigured {
            with_position,
            language,
            stem,
            remove_stop_words,
            ascii_folding,
            base_tokenizer,
        } => {
            let mut builder = FtsIndexBuilder::default()
                .with_position(*with_position)
                .stem(*stem)
                .remove_stop_words(*remove_stop_words)
                .ascii_folding(*ascii_folding);
            if let Some(lang) = language.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                builder = builder
                    .language(lang)
                    .map_err(|e| LanceError::invalid_input("language", e.to_string()))?;
            }
            if let Some(tok) = base_tokenizer
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                builder = builder.base_tokenizer(tok.to_owned());
            }
            (IndexType::Inverted, Box::new(builder))
        }
    })
}
