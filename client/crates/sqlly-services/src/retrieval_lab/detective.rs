use std::collections::{BTreeMap, BTreeSet};

use arrow_array::{Array, FixedSizeListArray, Float32Array};
use futures::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlly_core::CellValue;
use sqlly_lance::{
    BatchStream, CancellationToken, DataType, DistanceMetric, LanceAdapter, SchemaMetadata,
    SchemaRef, SearchMode as LanceSearchMode, SearchRequest, SqlRequest, SqlTable,
};
use sqlly_retrieval::detective::{
    CHECK_ANN_CANDIDATES, CHECK_ANN_INDEX_COVERAGE, CHECK_DUPLICATE_CROWDING, CHECK_EXACT_RANK,
    CHECK_FILTER_STAGE_EFFECT, CHECK_FTS, CHECK_METADATA_FILTERS, CHECK_ORIGINAL_RESULTS,
    CHECK_RERANKER, CHECK_STABLE_ID, CHECK_TARGET_EXISTS, CHECK_TARGET_TEXT, CHECK_TARGET_VECTOR,
    CounterfactualQuery, CounterfactualQueryKind, DetectiveCase, DetectiveReport, DetectiveTarget,
};
use sqlly_retrieval::{
    CheckId, DiagnosticEvidence, EvidenceSource, EvidenceUnavailable, ExecutionMode, FilterSpec,
    FilterStage, RecordId, Result, RunId, SearchConfig, SearchHit, SearchInput, SearchMode,
    VectorMetric,
};

#[path = "detective_caveat.rs"]
mod caveat;
pub use caveat::DetectiveCaveat;
#[path = "detective_counterfactual.rs"]
mod counterfactual;
#[path = "detective_filter_edit.rs"]
mod filter_edit;

pub use filter_edit::{FilterAcceptanceRow, TargetFilterAcceptance, target_filter_acceptance};
#[path = "detective_support.rs"]
mod support;
use support::*;
#[path = "detective_rank_checks.rs"]
mod rank_checks;
#[path = "detective_target_checks.rs"]
mod target_checks;

const SOURCE_ALIAS: &str = "__sqlly_detective_source";
const ID_ALIAS: &str = "__sqlly_detective_id";
const TEXT_ALIAS: &str = "__sqlly_detective_text";
const VECTOR_ALIAS: &str = "__sqlly_detective_vector";

pub struct RetrievalDetective<'a> {
    adapter: &'a LanceAdapter,
}

impl<'a> RetrievalDetective<'a> {
    pub fn new(adapter: &'a LanceAdapter) -> Self {
        Self { adapter }
    }

    pub async fn diagnose(
        &self,
        case: DetectiveCase,
        cancellation: CancellationToken,
    ) -> Result<DetectiveReport> {
        case.validate()?;
        let check_cancelled = || -> Result<()> {
            if cancellation.is_cancelled() {
                Err(sqlly_retrieval::RetrievalError::InvalidDomain(
                    "retrieval detective diagnosis was cancelled".into(),
                ))
            } else {
                Ok(())
            }
        };
        check_cancelled()?;
        let mut builder = ReportBuilder::new(&case);
        self.collect_original_membership(&case, &mut builder);

        let schema = self
            .adapter
            .schema(
                &case.original_run().config().dataset.table,
                Some(case.original_run().resolved_dataset().version),
                &cancellation,
            )
            .await
            .map_err(|error| self.error_message(error));
        check_cancelled()?;

        let id_type = schema.as_ref().ok().and_then(|schema| {
            schema
                .arrow_schema
                .field_with_name(&case.target().id_column)
                .ok()
                .map(|field| field.data_type().clone())
        });
        let id_mapping = schema
            .as_ref()
            .map(|schema| stable_id_mapping(schema, case.target()))
            .map_err(Clone::clone);
        let vector_schema = match &schema {
            Ok(schema) if raw_vector_parts(case.original_run().config()).is_some() => {
                vector_schema(schema, case.original_run().config())
            }
            Ok(_) => Ok(None),
            Err(error) => Err(error.clone()),
        };

        let lookup_dimensions = vector_schema
            .as_ref()
            .ok()
            .and_then(|dimensions| *dimensions)
            .filter(|dimensions| *dimensions <= case.limits().max_vector_dimensions)
            .unwrap_or(0);
        let lookup = if id_mapping.as_ref().is_ok_and(|supported| *supported) {
            let sql = target_lookup_sql(
                &case,
                lookup_dimensions,
                case.target().text_column.is_some(),
                None,
                id_type.as_ref(),
            );
            self.record_target_queries(&mut builder, &case, &sql);
            Some(
                self.lookup_target(
                    &case,
                    sql,
                    lookup_dimensions,
                    case.target().text_column.is_some(),
                    case.limits().max_target_matches,
                    &cancellation,
                )
                .await,
            )
        } else {
            None
        };
        check_cancelled()?;
        let lookup = lookup.as_ref();

        self.collect_target_existence(&case, lookup, &mut builder);
        self.collect_stable_id(&case, &id_mapping, lookup, &mut builder);
        self.collect_text(&case, lookup, &mut builder);
        self.collect_vector(
            &case,
            &schema,
            &vector_schema,
            lookup_dimensions,
            lookup,
            &mut builder,
        );
        self.collect_filter_acceptance(
            &case,
            lookup,
            id_type.as_ref(),
            &cancellation,
            &mut builder,
        )
        .await;
        check_cancelled()?;

        let target_exists = lookup
            .and_then(|lookup| lookup.as_ref().ok())
            .is_some_and(|lookup| !lookup.rows.is_empty());
        let exact = if target_exists && vector_schema.as_ref().is_ok_and(|schema| schema.is_some())
        {
            let mut config = case.original_run().config().clone();
            config.execution = ExecutionMode::Exact;
            config.top_k = case.limits().max_exact_rows;
            config.filters.clear();
            config.reranker = None;
            config.index_params.clear();
            builder.record_search(
                CheckId::from(CHECK_EXACT_RANK),
                CounterfactualQueryKind::ExactRank,
                config.clone(),
            );
            builder.record_search(
                CheckId::from(CHECK_DUPLICATE_CROWDING),
                CounterfactualQueryKind::DuplicateCrowding,
                config.clone(),
            );
            Some(self.run_search(&case, &config, None, &cancellation).await)
        } else {
            None
        };
        check_cancelled()?;
        let exact = exact.as_ref();
        self.collect_exact_rank(&case, lookup, vector_schema.as_ref(), exact, &mut builder);
        self.collect_duplicate_crowding(&case, exact, &mut builder);
        self.collect_filter_stage_effects(&case, target_exists, &cancellation, &mut builder)
            .await;
        check_cancelled()?;
        self.collect_ann_candidates(&case, &mut builder);
        self.collect_index_coverage(&case, &cancellation, &mut builder)
            .await;
        check_cancelled()?;
        self.collect_ann_exact_vs_ann(&case, target_exists, exact, &cancellation, &mut builder)
            .await;
        check_cancelled()?;
        self.collect_reranker(&case, &mut builder);
        self.collect_reranker_demotion(&case, target_exists, &cancellation, &mut builder)
            .await;
        check_cancelled()?;
        self.collect_fts(&case, &mut builder);
        builder.finish(case)
    }

    async fn lookup_target(
        &self,
        case: &DetectiveCase,
        sql: String,
        dimensions: usize,
        include_text: bool,
        max_matches: usize,
        cancellation: &CancellationToken,
    ) -> std::result::Result<TargetLookup, String> {
        let result = self
            .adapter
            .execute_sql(
                SqlRequest::new(sql, vec![scoped_table(case)]),
                cancellation.clone(),
            )
            .await
            .map_err(|error| self.error_message(error))?;
        let mut stream = result.stream;
        let max_rows = max_matches + 1;
        let mut matches = Vec::new();
        while let Some(batch) = stream.next().await {
            let batch = batch.map_err(|error| self.error_message(error))?;
            if matches.len().saturating_add(batch.num_rows()) > max_rows {
                return Err(format!(
                    "result exceeded the {max_rows}-row collection bound"
                ));
            }
            let id_col = batch.column(0);
            let id_reader = crate::lance_util::ScalarIdReader::from_array(id_col.as_ref());
            let mut offset = 1;
            let text_col = if include_text {
                let col = batch.column(offset);
                offset += 1;
                Some(col)
            } else {
                None
            };
            let vector_col = if dimensions > 0 {
                let col = batch.column(offset);
                let list = col
                    .as_any()
                    .downcast_ref::<FixedSizeListArray>()
                    .ok_or_else(|| "target vector column is not a fixed-size list".to_owned())?;
                let floats = list
                    .values()
                    .as_any()
                    .downcast_ref::<Float32Array>()
                    .ok_or_else(|| {
                        "target vector column does not hold Float32 components".to_owned()
                    })?;
                Some((list, floats))
            } else {
                None
            };
            for row in 0..batch.num_rows() {
                let id = match id_reader.get_string(row) {
                    Some(id) => id,
                    None => {
                        let cell = sqlly_engines::lance::arrow::cell_value(id_col.as_ref(), row);
                        return Err(format!("target ID mapping returned {cell:?}"));
                    }
                };
                let text = match text_col {
                    Some(col) => Some(
                        match sqlly_engines::lance::arrow::cell_value(col.as_ref(), row) {
                            CellValue::Null => TextPopulation::Null,
                            CellValue::Bool(false) => TextPopulation::Empty,
                            CellValue::Bool(true) => TextPopulation::Populated,
                            other => return Err(format!("target text check returned {other:?}")),
                        },
                    ),
                    None => None,
                };
                let vector = match vector_col {
                    Some((list, floats)) => {
                        if list.is_null(row) {
                            vec![None; dimensions]
                        } else {
                            let start = usize::try_from(list.value_offset(row))
                                .map_err(|_| "target vector has invalid offset".to_owned())?;
                            let width = usize::try_from(list.value_length()).unwrap_or(0);
                            let count = width.min(dimensions);
                            let mut components = Vec::with_capacity(dimensions);
                            for idx in 0..count {
                                let pos = start + idx;
                                if floats.is_null(pos) {
                                    components.push(None);
                                } else {
                                    components.push(Some(f64::from(floats.value(pos))));
                                }
                            }
                            components.resize(dimensions, None);
                            components
                        }
                    }
                    None => Vec::new(),
                };
                matches.push(TargetRow { id, text, vector });
            }
        }
        let truncated = matches.len() > max_matches;
        matches.truncate(max_matches);
        Ok(TargetLookup {
            rows: matches,
            truncated,
        })
    }

    async fn run_search(
        &self,
        case: &DetectiveCase,
        config: &SearchConfig,
        prefilter: Option<bool>,
        cancellation: &CancellationToken,
    ) -> std::result::Result<NativeSearch, String> {
        let (query, vector_field, metric) = raw_vector_parts(config).ok_or_else(|| {
            "native counterfactual search requires a raw vector, vector field, and metric"
                .to_owned()
        })?;
        let vector: Vec<f32> = query
            .iter()
            .map(|value| {
                let converted = *value as f32;
                if converted.is_finite() {
                    Ok(converted)
                } else {
                    Err(
                        "query vector cannot be represented as finite Float32 components"
                            .to_owned(),
                    )
                }
            })
            .collect::<std::result::Result<_, _>>()?;
        let expression = config.filters.first().map(|filter| {
            if config.filters.len() == 1 {
                filter.expression.clone()
            } else {
                combined_filters(&config.filters)
            }
        });
        let native_prefilter = prefilter.unwrap_or_else(|| {
            config
                .filters
                .first()
                .is_none_or(|filter| filter.stage == FilterStage::PreFilter)
        });
        let mut request = SearchRequest::new(&config.dataset.table, vector_field, vector);
        request.version = Some(case.original_run().resolved_dataset().version);
        request.k = config.top_k;
        request.mode = match config.execution {
            ExecutionMode::Exact => LanceSearchMode::Exact,
            ExecutionMode::Approximate => LanceSearchMode::Approximate,
        };
        request.metric = match metric {
            VectorMetric::Euclidean => DistanceMetric::L2,
            VectorMetric::Cosine => DistanceMetric::Cosine,
            VectorMetric::DotProduct => DistanceMetric::Dot,
            VectorMetric::Hamming => DistanceMetric::Hamming,
        };
        let mut distance_lower: Option<f32> = None;
        let mut distance_upper: Option<f32> = None;
        for (name, value) in &config.index_params {
            match name.as_str() {
                "distance_lower_bound" | "distance_upper_bound" => {
                    let parsed = value
                        .as_f64()
                        .map(|v| v as f32)
                        .filter(|v| v.is_finite())
                        .ok_or_else(|| {
                            format!("index parameter `{name}` must be a finite number")
                        })?;
                    if name == "distance_lower_bound" {
                        distance_lower = Some(parsed);
                    } else {
                        distance_upper = Some(parsed);
                    }
                }
                "nprobes" | "refine_factor" | "ef"
                    if config.execution == ExecutionMode::Approximate =>
                {
                    let parsed = value
                        .as_u64()
                        .and_then(|value| u32::try_from(value).ok())
                        .filter(|value| *value > 0)
                        .ok_or_else(|| {
                            format!("index parameter `{name}` must be a positive integer")
                        })?;
                    match name.as_str() {
                        "nprobes" => request.nprobes = Some(parsed),
                        "refine_factor" => request.refine_factor = Some(parsed),
                        "ef" => request.ef = Some(parsed),
                        _ => unreachable!(),
                    }
                }
                "fast_search" if config.execution == ExecutionMode::Approximate => {
                    request.fast_search = value.as_bool().ok_or_else(|| {
                        "index parameter `fast_search` must be a boolean".to_owned()
                    })?;
                }
                "nprobes" | "refine_factor" | "ef" | "fast_search" => {}
                other => return Err(format!("unsupported index parameter `{other}`")),
            }
        }
        if distance_lower.is_some() || distance_upper.is_some() {
            request.distance_range = Some((distance_lower, distance_upper));
        }
        request.projection = vec![case.target().id_column.clone()];
        if config.execution == ExecutionMode::Exact {
            if !request
                .projection
                .iter()
                .any(|column| column == vector_field)
            {
                request.projection.push(vector_field.to_owned());
            }
            if let Some(text_column) = case.target().text_column.as_deref()
                && !request
                    .projection
                    .iter()
                    .any(|column| column == text_column)
            {
                request.projection.push(text_column.to_owned());
            }
        }
        request.filter = expression;
        request.prefilter = native_prefilter;
        let result = self
            .adapter
            .search(request, cancellation.clone())
            .await
            .map_err(|error| self.error_message(error))?;
        let provenance = result.provenance.clone();
        let rows = collect_search_rows(
            result.schema,
            result.stream,
            config.top_k,
            &provenance.score.column,
            vector_field,
            case.target().text_column.as_deref(),
        )
        .await
        .map_err(|error| self.error_message(error))?;
        Ok(NativeSearch { rows, provenance })
    }

    fn record_target_queries(&self, builder: &mut ReportBuilder, case: &DetectiveCase, sql: &str) {
        for check in [
            CHECK_TARGET_EXISTS,
            CHECK_STABLE_ID,
            CHECK_TARGET_TEXT,
            CHECK_TARGET_VECTOR,
        ] {
            if check == CHECK_TARGET_TEXT && case.target().text_column.is_none() {
                continue;
            }
            if check == CHECK_TARGET_VECTOR
                && raw_vector_parts(case.original_run().config()).is_none()
            {
                continue;
            }
            builder.record_sql(
                CheckId::from(check),
                CounterfactualQueryKind::TargetLookup,
                sql.to_owned(),
            );
        }
    }

    fn error_message(&self, error: impl std::fmt::Display) -> String {
        crate::lance_util::redact_adapter_path(self.adapter, error)
    }
}

pub async fn diagnose_lance(
    adapter: &LanceAdapter,
    case: DetectiveCase,
    cancellation: CancellationToken,
) -> Result<DetectiveReport> {
    RetrievalDetective::new(adapter)
        .diagnose(case, cancellation)
        .await
}

#[derive(Debug)]
struct TargetLookup {
    rows: Vec<TargetRow>,
    truncated: bool,
}

#[derive(Debug)]
struct TargetRow {
    id: String,
    text: Option<TextPopulation>,
    vector: Vec<Option<f64>>,
}

#[derive(Clone, Copy, Debug)]
enum TextPopulation {
    Null,
    Empty,
    Populated,
}

#[derive(Debug)]
struct NativeSearch {
    rows: Vec<NativeHit>,
    provenance: sqlly_lance::SearchProvenance,
}

#[derive(Debug)]
struct NativeHit {
    record_id: Option<String>,
    distance: Option<f64>,
    non_finite_distance: bool,
    content_fingerprint: Option<[u8; 32]>,
    vector_fingerprint: Option<[u8; 32]>,
}

struct ReportBuilder {
    run_id: RunId,
    evidence: Vec<DiagnosticEvidence>,
    queries: Vec<CounterfactualQuery>,
}

impl ReportBuilder {
    fn new(case: &DetectiveCase) -> Self {
        Self {
            run_id: case.original_run().run_id().clone(),
            evidence: Vec::new(),
            queries: Vec::new(),
        }
    }

    fn failed(&self, check: &str, source: EvidenceSource, message: &str) -> DiagnosticEvidence {
        DiagnosticEvidence::not_available(
            self.run_id.clone(),
            CheckId::from(check),
            source,
            EvidenceUnavailable::CheckFailed {
                message: message.to_owned(),
            },
        )
    }

    fn record_sql(
        &mut self,
        check_id: CheckId,
        kind: CounterfactualQueryKind,
        sql: String,
    ) -> usize {
        self.queries
            .push(CounterfactualQuery::sql(check_id, kind, sql));
        self.queries.len() - 1
    }

    fn record_search(
        &mut self,
        check_id: CheckId,
        kind: CounterfactualQueryKind,
        search: SearchConfig,
    ) -> usize {
        self.queries
            .push(CounterfactualQuery::search(check_id, kind, search));
        self.queries.len() - 1
    }

    fn push(
        &mut self,
        case: &DetectiveCase,
        mut evidence: DiagnosticEvidence,
        query_indices: &[usize],
    ) {
        evidence
            .scope
            .insert("target_record_id".into(), json!(case.target().record_id));
        evidence.scope.insert(
            "dataset_version".into(),
            json!(case.original_run().resolved_dataset().version),
        );
        evidence.scope.insert(
            "table".into(),
            json!(case.original_run().config().dataset.table),
        );
        if !query_indices.is_empty() {
            evidence
                .scope
                .insert("counterfactual_query_indices".into(), json!(query_indices));
        }
        self.evidence.push(evidence);
    }

    fn finish(self, case: DetectiveCase) -> Result<DetectiveReport> {
        DetectiveReport::new(case, self.evidence, self.queries)
    }
}
