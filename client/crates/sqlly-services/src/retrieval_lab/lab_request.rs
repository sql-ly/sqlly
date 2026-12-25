//! Builds the native Lance search request for one frozen lab configuration and
//! maps its hits, scores and execution mode back to retrieval-lab types.

use super::*;

pub(super) fn required_column(
    schema: &SchemaRef,
    name: &str,
) -> std::result::Result<usize, String> {
    schema.index_of(name).map_err(|error| {
        format!("the search result is missing required provenance column `{name}`: {error}")
    })
}

pub(super) fn native_diagnostics(
    run_id: &RunId,
    legacy_execution: ExecutionMode,
    provenance: &NativeProvenance,
) -> Vec<DiagnosticEvidence> {
    let score = provenance.score();
    let role = match score.kind {
        ScoreKind::NativeDistance => "distance",
        ScoreKind::NativeBm25 => "bm25",
        ScoreKind::DerivedRrf => "rrf_relevance",
    };
    let mut execution = DiagnosticEvidence::verified(
        run_id.clone(),
        CheckId::from(CHECK_NATIVE_EXECUTION),
        EvidenceSource::Engine,
        provenance.as_json(),
    );
    execution
        .scope
        .insert("legacy_execution_mode".into(), json!(legacy_execution));
    vec![
        execution,
        DiagnosticEvidence::verified(
            run_id.clone(),
            CheckId::from(CHECK_SCORE_SEMANTICS),
            EvidenceSource::Engine,
            json!({
                "column": score.column,
                "kind": score.kind,
                "role": role,
                "metric": score.metric,
                "smaller_is_better": score.smaller_is_better,
            }),
        ),
    ]
}

pub(super) fn native_request(
    request: &LabRunRequest<'_>,
    id_column: &str,
    query: Option<&ResolvedQueryVector>,
) -> Result<NativeRequest> {
    validate_frozen_config(request)?;
    let config = request.config;
    match config.mode {
        SearchMode::RawVector => {
            if config.reranker.is_some() || config.fusion.is_some() {
                return Err(RetrievalError::InvalidDomain(
                    "raw-vector Search Lab cannot reproduce reranking or fusion settings".into(),
                ));
            }
            if !config.fts_fields.is_empty() {
                return Err(RetrievalError::InvalidDomain(
                    "raw-vector Search Lab cannot reproduce FTS fields".into(),
                ));
            }
            let SearchInput::Vector(vector) = &config.input else {
                return Err(RetrievalError::InvalidDomain(
                    "native Search Lab requires a raw query vector".into(),
                ));
            };
            Ok(NativeRequest::Vector(vector_request(
                config,
                vector,
                id_column,
                request.resolved_dataset.version,
            )?))
        }
        SearchMode::FullText => {
            if config.reranker.is_some() {
                return Err(RetrievalError::InvalidDomain(
                    "native full-text Search Lab cannot reproduce an external reranker".into(),
                ));
            }
            if config.fusion.is_some() {
                return Err(RetrievalError::InvalidDomain(
                    "full-text Search Lab cannot apply a fusion configuration".into(),
                ));
            }
            if !config.index_params.is_empty() {
                return Err(RetrievalError::InvalidDomain(
                    "full-text search cannot reproduce vector index parameters".into(),
                ));
            }
            if config.execution != ExecutionMode::Exact {
                return Err(RetrievalError::InvalidDomain(
                    "full-text search has no approximate vector execution mode".into(),
                ));
            }
            let text_column = one_fts_field(config)?;
            let SearchInput::Text(text) = &config.input else {
                return Err(RetrievalError::InvalidDomain(
                    "native full-text Search Lab requires a text query".into(),
                ));
            };
            let mut native =
                FullTextSearchRequest::new(&config.dataset.table, text_column, text.clone());
            native.version = Some(request.resolved_dataset.version);
            native.k = config.top_k;
            native.projection = vec![id_column.to_owned()];
            let (filter, prefilter) = native_filters(config)?;
            native.filter = filter;
            native.prefilter = prefilter;
            Ok(NativeRequest::FullText {
                request: native,
                execution: config.execution,
            })
        }
        SearchMode::Hybrid => {
            if config.reranker.is_some() {
                return Err(RetrievalError::InvalidDomain(
                    "native hybrid Search Lab cannot reproduce an external reranker".into(),
                ));
            }
            let rank_constant = match config.fusion {
                Some(FusionConfig::ReciprocalRankFusion { rank_constant }) if rank_constant > 0 => {
                    rank_constant
                }
                Some(FusionConfig::ReciprocalRankFusion { .. }) => {
                    return Err(RetrievalError::InvalidDomain(
                        "hybrid RRF rank constant must be greater than zero".into(),
                    ));
                }
                None => {
                    return Err(RetrievalError::InvalidDomain(
                        "native hybrid Search Lab requires explicit reciprocal rank fusion".into(),
                    ));
                }
            };
            let text_column = one_fts_field(config)?;
            let SearchInput::Hybrid {
                vector: Some(vector),
                text,
            } = &config.input
            else {
                return Err(RetrievalError::InvalidDomain(
                    "native hybrid Search Lab requires a raw query vector; text embedding is not performed"
                        .into(),
                ));
            };
            let vector =
                vector_request(config, vector, id_column, request.resolved_dataset.version)?;
            let mut native = HybridSearchRequest::new(vector, text_column, text.clone());
            native.rrf = ReciprocalRankFusion { rank_constant };
            Ok(NativeRequest::Hybrid {
                request: native,
                execution: config.execution,
            })
        }
        SearchMode::TextToVector | SearchMode::SimilarToRow => {
            if config.reranker.is_some() || config.fusion.is_some() || !config.fts_fields.is_empty()
            {
                return Err(RetrievalError::InvalidDomain(
                    "text-to-vector and similar-to-row search cannot apply reranking, fusion, or FTS fields"
                        .into(),
                ));
            }
            let query = query.ok_or_else(|| {
                RetrievalError::InvalidDomain("the query vector was not resolved".into())
            })?;
            let mut native = vector_request(
                config,
                &query.vector,
                id_column,
                request.resolved_dataset.version,
            )?;
            if query.exclude.is_some() {
                // Ask for one extra row so dropping the source keeps top K.
                native.k = config.top_k.saturating_add(1);
            }
            Ok(NativeRequest::Vector(native))
        }
    }
}

/// Configuration problems that are refused before any work runs.
pub(super) fn preflight_query_input(
    config: &SearchConfig,
    embedder: Option<&QueryEmbedder>,
) -> Result<()> {
    if config.mode != SearchMode::TextToVector {
        return Ok(());
    }
    let embedder = embedder.ok_or_else(|| {
        RetrievalError::InvalidDomain(
            "text-to-vector search needs an explicitly configured embedding provider; none is attached"
                .into(),
        )
    })?;
    if config.model.as_ref() != Some(embedder.model()) {
        return Err(RetrievalError::InvalidDomain(
            "the configured embedding provider's model differs from the search's frozen query model; vectors from different models are never compared"
                .into(),
        ));
    }
    Ok(())
}

pub(super) fn exclude_source_row(
    query: &mut ResolvedQueryVector,
    hits: &mut Vec<SearchHit>,
    top_k: usize,
) {
    let Some(source) = &query.exclude else {
        return;
    };
    let before = hits.len();
    hits.retain(|hit| &hit.record_id != source);
    let removed = hits.len() < before;
    hits.truncate(top_k);
    if let Value::Object(evidence) = &mut query.evidence {
        evidence.insert("source_row_returned_and_removed".into(), json!(removed));
    }
}

pub(super) fn validate_frozen_config(request: &LabRunRequest<'_>) -> Result<()> {
    request.config.validate()?;
    request.resolved_dataset.validate()?;
    if request.config.dataset.id != request.resolved_dataset.id {
        return Err(RetrievalError::InvalidDomain(
            "resolved dataset ID differs from the frozen intent".into(),
        ));
    }
    if request.config.mode != SearchMode::FullText {
        let model = request.config.model.as_ref().ok_or_else(|| {
            RetrievalError::InvalidDomain("vector search requires a model".into())
        })?;
        let vector_field = request.config.vector_field.as_deref().ok_or_else(|| {
            RetrievalError::InvalidDomain("vector search requires a vector field".into())
        })?;
        let corpus = request
            .resolved_dataset
            .corpora
            .get(vector_field)
            .ok_or_else(|| {
                RetrievalError::InvalidDomain(format!(
                    "resolved dataset has no declared corpus for vector field `{vector_field}`"
                ))
            })?;
        validate_model_compatibility(model, corpus)?;
    }
    Ok(())
}

pub(super) fn one_fts_field(config: &SearchConfig) -> Result<&str> {
    match config.fts_fields.as_slice() {
        [field] => Ok(field),
        [] => Err(RetrievalError::InvalidDomain(
            "native full-text and hybrid search require exactly one explicitly selected FTS field"
                .into(),
        )),
        _ => Err(RetrievalError::InvalidDomain(
            "native full-text and hybrid search cannot choose between multiple FTS fields; select exactly one"
                .into(),
        )),
    }
}

pub(super) fn vector_request(
    config: &SearchConfig,
    vector: &[f64],
    id_column: &str,
    version: u64,
) -> Result<SearchRequest> {
    let vector_field = config.vector_field.as_deref().ok_or_else(|| {
        RetrievalError::InvalidDomain("raw-vector search requires a vector field".into())
    })?;
    let metric = config.metric.ok_or_else(|| {
        RetrievalError::InvalidDomain("raw-vector search requires a distance metric".into())
    })?;
    let vector = vector
        .iter()
        .map(|value| {
            let converted = *value as f32;
            if converted.is_finite() {
                Ok(converted)
            } else {
                Err(RetrievalError::InvalidDomain(
                    "query vector cannot be represented as finite Float32 components".into(),
                ))
            }
        })
        .collect::<Result<Vec<_>>>()?;
    let mut native = SearchRequest::new(&config.dataset.table, vector_field, vector);
    native.version = Some(version);
    native.k = config.top_k;
    native.mode = match config.execution {
        ExecutionMode::Exact => LanceSearchMode::Exact,
        ExecutionMode::Approximate => LanceSearchMode::Approximate,
    };
    native.metric = match metric {
        VectorMetric::Euclidean => DistanceMetric::L2,
        VectorMetric::Cosine => DistanceMetric::Cosine,
        VectorMetric::DotProduct => DistanceMetric::Dot,
        VectorMetric::Hamming => DistanceMetric::Hamming,
    };
    native.projection = vec![id_column.to_owned()];
    let mut distance_lower: Option<f32> = None;
    let mut distance_upper: Option<f32> = None;
    for (name, value) in &config.index_params {
        match name.as_str() {
            "nprobes" | "refine_factor" | "ef" => {
                let parsed = value
                    .as_u64()
                    .and_then(|value| u32::try_from(value).ok())
                    .filter(|value| *value > 0)
                    .ok_or_else(|| {
                        RetrievalError::InvalidDomain(format!(
                            "index parameter `{name}` must be a positive 32-bit integer"
                        ))
                    })?;
                match name.as_str() {
                    "nprobes" => native.nprobes = Some(parsed),
                    "refine_factor" => native.refine_factor = Some(parsed),
                    "ef" => native.ef = Some(parsed),
                    _ => unreachable!(),
                }
            }
            "fast_search" => {
                native.fast_search = value.as_bool().ok_or_else(|| {
                    RetrievalError::InvalidDomain(
                        "index parameter `fast_search` must be a boolean".into(),
                    )
                })?;
            }
            "distance_lower_bound" | "distance_upper_bound" => {
                let parsed = value
                    .as_f64()
                    .map(|v| v as f32)
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| {
                        RetrievalError::InvalidDomain(format!(
                            "index parameter `{name}` must be a finite number"
                        ))
                    })?;
                if name == "distance_lower_bound" {
                    distance_lower = Some(parsed);
                } else {
                    distance_upper = Some(parsed);
                }
            }
            _ => {
                return Err(RetrievalError::InvalidDomain(format!(
                    "native Search Lab does not support index parameter `{name}`"
                )));
            }
        }
    }
    if distance_lower.is_some() || distance_upper.is_some() {
        native.distance_range = Some((distance_lower, distance_upper));
    }
    let (filter, prefilter) = native_filters(config)?;
    native.filter = filter;
    native.prefilter = prefilter;
    Ok(native)
}

pub(super) fn native_filters(config: &SearchConfig) -> Result<(Option<String>, bool)> {
    if config.filters.len() > 1 {
        let stage = config.filters[0].stage;
        if config.filters.iter().any(|filter| filter.stage != stage) {
            return Err(RetrievalError::InvalidDomain(
                "mixed pre/post-filter stages cannot be represented by one native search request"
                    .into(),
            ));
        }
    }
    let Some(stage) = config.filters.first().map(|filter| filter.stage) else {
        return Ok((None, true));
    };
    Ok((
        Some(
            config
                .filters
                .iter()
                .map(|filter| format!("({})", filter.expression))
                .collect::<Vec<_>>()
                .join(" AND "),
        ),
        stage == FilterStage::PreFilter,
    ))
}

pub(super) fn search_hit(
    values: &[CellValue],
    id_index: usize,
    score_index: usize,
) -> std::result::Result<SearchHit, String> {
    let id = match values.get(id_index) {
        Some(CellValue::String(value)) if !value.is_empty() => value.clone(),
        Some(CellValue::I64(value)) => value.to_string(),
        Some(CellValue::F64(value)) if value.is_finite() => value.to_string(),
        other => return Err(format!("unsupported or null stable ID {other:?}")),
    };
    let score = optional_score(values, score_index, "score")?;
    Ok(SearchHit::new(RecordId::from(id), score))
}

pub(super) fn hybrid_component(
    values: &[CellValue],
    columns: &HybridColumns,
    fused_rank: usize,
    hit: &SearchHit,
) -> std::result::Result<Value, String> {
    let row_id = optional_u64(values, columns.row_id, "_rowid")?
        .ok_or_else(|| "hybrid result has a null `_rowid`".to_owned())?;
    Ok(json!({
        "record_id": hit.record_id,
        "fused_rank": fused_rank,
        "_rowid": row_id,
        "_relevance_score": hit.score,
        "_vector_rank": optional_u64(values, columns.vector_rank, "_vector_rank")?,
        "_fts_rank": optional_u64(values, columns.full_text_rank, "_fts_rank")?,
        "_vector_distance": optional_score(values, columns.vector_score, "_vector_distance")?,
        "_fts_score": optional_score(values, columns.full_text_score, "_fts_score")?,
    }))
}

pub(super) fn optional_score(
    values: &[CellValue],
    index: usize,
    name: &str,
) -> std::result::Result<Option<f64>, String> {
    match values.get(index) {
        Some(CellValue::F64(value)) if value.is_finite() => Ok(Some(*value)),
        Some(CellValue::I64(value)) => Ok(Some(*value as f64)),
        Some(CellValue::Null) | None => Ok(None),
        other => Err(format!("unsupported {name} {other:?}")),
    }
}

pub(super) fn optional_u64(
    values: &[CellValue],
    index: usize,
    name: &str,
) -> std::result::Result<Option<u64>, String> {
    match values.get(index) {
        Some(CellValue::I64(value)) if *value >= 0 => Ok(Some(*value as u64)),
        Some(CellValue::String(value)) => value
            .parse::<u64>()
            .map(Some)
            .map_err(|error| format!("unsupported {name} `{value}`: {error}")),
        Some(CellValue::Null) | None => Ok(None),
        other => Err(format!("unsupported {name} {other:?}")),
    }
}

pub(super) fn execution_mode(mode: LanceSearchMode) -> ExecutionMode {
    match mode {
        LanceSearchMode::Exact => ExecutionMode::Exact,
        LanceSearchMode::Approximate => ExecutionMode::Approximate,
    }
}

pub(super) fn native_execution(mode: LanceSearchMode) -> SearchExecution {
    match mode {
        LanceSearchMode::Exact => SearchExecution::Exact,
        LanceSearchMode::Approximate => SearchExecution::Ann,
    }
}
