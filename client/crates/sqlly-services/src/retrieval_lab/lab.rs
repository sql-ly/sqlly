use std::collections::BTreeMap;
use std::time::Instant;

use super::query_input::{QueryEmbedder, ResolvedQueryVector, resolve_query_vector};
use chrono::Utc;
use futures::StreamExt;
use serde_json::{Value, json};
use sqlly_core::CellValue;
use sqlly_lance::{
    BatchStream, CancellationToken, DistanceMetric, LanceAdapter, SchemaRef, ScoreKind,
    SearchExecution, SearchMode as LanceSearchMode, SearchProvenance, SearchRequest,
    search_modes::{
        FullTextSearchProvenance, FullTextSearchRequest, HybridSearchProvenance,
        HybridSearchRequest, ReciprocalRankFusion,
    },
};
use sqlly_retrieval::{
    CheckId, DiagnosticEvidence, EngineProvenance, EvidenceSource, ExecutionMode, ExecutionPolicy,
    FilterStage, FusionConfig, LabRunRequest, LabRunner, LatencyMeasurement, QueryId, RecordId,
    Result, RetrievalError, RunId, RunProvenance, SearchConfig, SearchHit, SearchInput, SearchMode,
    SearchOutcome, SearchRun, VectorMetric, type_7_percentile, validate_model_compatibility,
};
#[path = "lab_request.rs"]
mod request;
use request::*;

const MAX_SAMPLE_COUNT: u32 = 20;
const CHECK_NATIVE_EXECUTION: &str = "execution.native";
const CHECK_SCORE_SEMANTICS: &str = "score.semantics";
pub const CHECK_HYBRID_COMPONENTS: &str = "hybrid.components";
/// How a text-to-vector or similar-to-row query vector was obtained.
pub const CHECK_QUERY_VECTOR_SOURCE: &str = "query.vector_source";

pub struct NativeLabRunner {
    adapter: LanceAdapter,
    id_column: String,
    cancellation: CancellationToken,
    runtime: tokio::runtime::Handle,
    embedder: Option<QueryEmbedder>,
}

impl NativeLabRunner {
    pub fn new(
        adapter: &LanceAdapter,
        id_column: impl Into<String>,
        cancellation: CancellationToken,
        runtime: tokio::runtime::Handle,
    ) -> Result<Self> {
        let id_column = id_column.into();
        if id_column.trim().is_empty() {
            return Err(RetrievalError::InvalidDomain(
                "native Search Lab requires a stable ID column".into(),
            ));
        }
        Ok(Self {
            adapter: adapter.clone(),
            id_column,
            cancellation,
            runtime,
            embedder: None,
        })
    }

    /// Attach the explicitly configured provider that text-to-vector searches
    /// use. Without one, those searches are refused.
    pub fn with_query_embedder(mut self, embedder: QueryEmbedder) -> Self {
        self.embedder = Some(embedder);
        self
    }

    pub async fn run_async(&self, request: LabRunRequest<'_>) -> Result<SearchRun> {
        if request.execution.sample_count == 0 || request.execution.sample_count > MAX_SAMPLE_COUNT
        {
            return Err(RetrievalError::InvalidDomain(format!(
                "sample count must be in 1..={MAX_SAMPLE_COUNT}"
            )));
        }
        validate_frozen_config(&request)?;
        preflight_query_input(request.config, self.embedder.as_ref())?;
        let run_id = RunId::from(format!("{}:{}", request.lane_id, request.query.id));
        let query = match resolve_query_vector(
            request.config,
            self.embedder.as_ref(),
            &self.adapter,
            &self.id_column,
            request.resolved_dataset.version,
            &self.cancellation,
        )
        .await
        {
            Ok(query) => query,
            Err(error) => {
                return self.finish_run(
                    &request,
                    run_id,
                    SearchOutcome::failed(self.redacted(error)),
                    request.execution,
                    request.config.execution,
                    None,
                    Vec::new(),
                    None,
                );
            }
        };
        let native = native_request(&request, &self.id_column, query.as_ref())?;
        let mut query = query;
        let mut first = None;
        let mut timings = Vec::new();
        for _ in 0..request.execution.sample_count {
            let mut attempt = self.run_once(&native, &run_id, &request.query.id).await?;
            if let (Some(query), SearchOutcome::Succeeded { hits }) =
                (&mut query, &mut attempt.outcome)
            {
                exclude_source_row(query, hits, request.config.top_k);
            }
            let execution = attempt.execution;
            let elapsed = attempt.elapsed;
            let diagnostics = attempt.diagnostics;
            match attempt.outcome {
                SearchOutcome::Succeeded { hits } => {
                    if let Some((first_hits, first_execution, _)) = &first {
                        if first_hits != &hits || first_execution != &execution {
                            return self.finish_run(
                                &request,
                                run_id,
                                SearchOutcome::failed(
                                    "repeated searches returned different ordered IDs; this run is not a stable measurement",
                                ),
                                request.execution,
                                execution,
                                Some(elapsed),
                                diagnostics,
                                query.as_ref(),
                            );
                        }
                    } else {
                        first = Some((hits, execution, diagnostics.clone()));
                    }
                    timings.push(elapsed.nanos);
                }
                outcome => {
                    return self.finish_run(
                        &request,
                        run_id,
                        outcome,
                        request.execution,
                        execution,
                        Some(elapsed),
                        diagnostics,
                        query.as_ref(),
                    );
                }
            }
        }
        let median = type_7_percentile(&timings, 0.5)?.value.ok_or_else(|| {
            RetrievalError::InvalidDomain("measured latency has no median".into())
        })?;
        let (hits, execution, diagnostics) = first.ok_or_else(|| {
            RetrievalError::InvalidDomain("no successful search attempt was recorded".into())
        })?;
        self.finish_run(
            &request,
            run_id,
            SearchOutcome::succeeded(hits),
            request.execution,
            execution,
            Some(LatencyMeasurement::measured(
                median.min(u64::MAX as f64) as u64
            )),
            diagnostics,
            query.as_ref(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_run(
        &self,
        request: &LabRunRequest<'_>,
        run_id: RunId,
        outcome: SearchOutcome,
        policy: ExecutionPolicy,
        execution: ExecutionMode,
        timing: Option<LatencyMeasurement>,
        mut diagnostics: Vec<DiagnosticEvidence>,
        query: Option<&ResolvedQueryVector>,
    ) -> Result<SearchRun> {
        if let Some(query) = query {
            diagnostics.push(DiagnosticEvidence::verified(
                run_id.clone(),
                CheckId::from(CHECK_QUERY_VECTOR_SOURCE),
                EvidenceSource::Measured,
                query.evidence.clone(),
            ));
        }
        let usage = query.map(|query| query.usage.clone()).unwrap_or_default();
        let mut provenance = EngineProvenance::new(
            self.adapter.backend().to_string(),
            self.adapter
                .capabilities()
                .sdk
                .lancedb
                .clone()
                .unwrap_or_else(|| self.adapter.capabilities().sdk.lance.clone()),
            "sqlly-lance",
            env!("CARGO_PKG_VERSION"),
            execution,
        );
        provenance.warm_state = policy.warm_state;
        provenance.sample_count = Some(policy.sample_count);
        provenance.captured_at = Some(Utc::now());
        provenance.environment = BTreeMap::from([
            ("os".into(), std::env::consts::OS.into()),
            ("arch".into(), std::env::consts::ARCH.into()),
        ]);
        SearchRun::new(
            run_id,
            request.query.id.clone(),
            request.config.clone(),
            request.resolved_dataset.clone(),
            RunProvenance::Engine(provenance),
            timing,
            outcome,
            diagnostics,
        )?
        .with_external_usage(usage)
    }

    async fn run_once(
        &self,
        request: &NativeRequest,
        run_id: &RunId,
        query_id: &QueryId,
    ) -> Result<Attempt> {
        let started = Instant::now();
        let elapsed_now = || {
            LatencyMeasurement::measured(started.elapsed().as_nanos().min(u64::MAX as u128) as u64)
        };
        let result = request
            .execute(&self.adapter, self.cancellation.clone())
            .await;
        let requested_execution = request.requested_execution();
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                return Ok(Attempt {
                    outcome: if self.cancellation.is_cancelled() {
                        SearchOutcome::cancelled(self.redacted(error))
                    } else {
                        SearchOutcome::failed(self.redacted(error))
                    },
                    execution: requested_execution,
                    elapsed: elapsed_now(),
                    diagnostics: Vec::new(),
                });
            }
        };
        let NativeResult {
            schema,
            mut stream,
            provenance,
        } = result;
        let diagnostics = native_diagnostics(run_id, requested_execution, &provenance);
        if !request.execution_matches(&provenance) {
            let elapsed = elapsed_now();
            // The usual cause: the column's vector index was built for
            // another metric, so the engine brute-forced the query instead.
            let mismatch = match request.approximate_vector() {
                Some(vector) => self.index_metric_mismatch(vector).await,
                None => None,
            };
            return Ok(Attempt {
                outcome: SearchOutcome::failed(mismatch.unwrap_or_else(|| {
                    format!(
                        "requested {} execution could not be verified from the engine plan",
                        request.execution_description()
                    )
                })),
                execution: requested_execution,
                elapsed,
                diagnostics,
            });
        }
        if provenance
            .run()
            .tables
            .first()
            .is_none_or(|table| Some(table.version) != request.version())
        {
            return Ok(Attempt {
                outcome: SearchOutcome::failed(
                    "the engine searched a different dataset version than the frozen experiment",
                ),
                execution: requested_execution,
                elapsed: elapsed_now(),
                diagnostics,
            });
        }
        let columns = match ResultColumns::new(&schema, &self.id_column, &provenance) {
            Ok(columns) => columns,
            Err(error) => {
                return Ok(Attempt {
                    outcome: SearchOutcome::failed(error),
                    execution: requested_execution,
                    elapsed: elapsed_now(),
                    diagnostics,
                });
            }
        };
        let actual_execution = provenance.execution();
        let mut hits = Vec::new();
        let mut component_hits = Vec::new();
        while let Some(batch) = stream.next().await {
            let batch = match batch {
                Ok(batch) => batch,
                Err(error) => {
                    return Ok(Attempt {
                        outcome: if self.cancellation.is_cancelled() {
                            SearchOutcome::cancelled(self.redacted(error))
                        } else {
                            SearchOutcome::failed(self.redacted(error))
                        },
                        execution: requested_execution,
                        elapsed: elapsed_now(),
                        diagnostics,
                    });
                }
            };
            for row_index in 0..batch.num_rows() {
                let values = sqlly_engines::lance::arrow::row_values(&batch, row_index);
                let hit = match search_hit(&values, columns.id, columns.score) {
                    Ok(hit) => hit,
                    Err(error) => {
                        return Ok(Attempt {
                            outcome: SearchOutcome::failed(format!(
                                "query `{query_id}` returned invalid result data: {error}"
                            )),
                            execution: requested_execution,
                            elapsed: elapsed_now(),
                            diagnostics,
                        });
                    }
                };
                if let Some(component) = &columns.hybrid {
                    match hybrid_component(&values, component, hits.len() + 1, &hit) {
                        Ok(evidence) => component_hits.push(evidence),
                        Err(error) => {
                            return Ok(Attempt {
                                outcome: SearchOutcome::failed(format!(
                                    "query `{query_id}` returned invalid hybrid evidence: {error}"
                                )),
                                execution: requested_execution,
                                elapsed: elapsed_now(),
                                diagnostics,
                            });
                        }
                    }
                }
                hits.push(hit);
            }
        }
        let elapsed = elapsed_now();
        if self.cancellation.is_cancelled() {
            return Ok(Attempt {
                outcome: SearchOutcome::cancelled("the search was cancelled"),
                execution: requested_execution,
                elapsed,
                diagnostics,
            });
        }
        let mut diagnostics = diagnostics;
        if let NativeProvenance::Hybrid(hybrid) = &provenance {
            diagnostics.push(DiagnosticEvidence::verified(
                run_id.clone(),
                CheckId::from(CHECK_HYBRID_COMPONENTS),
                EvidenceSource::Engine,
                json!({
                    "measurement": hybrid.fusion.measurement,
                    "rank_constant": hybrid.fusion.rank_constant,
                    "component_plans": hybrid.component_plans,
                    "hits": component_hits,
                }),
            ));
        }
        let execution = match actual_execution {
            SearchExecution::Exact => ExecutionMode::Exact,
            SearchExecution::Ann => ExecutionMode::Approximate,
            SearchExecution::FullText | SearchExecution::HybridRrf => requested_execution,
            SearchExecution::Unknown => requested_execution,
        };
        Ok(Attempt {
            outcome: SearchOutcome::succeeded(hits),
            execution,
            elapsed,
            diagnostics,
        })
    }

    /// Why an approximate search could not use the column's vector index,
    /// when every index on the column was built for another metric.
    async fn index_metric_mismatch(&self, vector: &SearchRequest) -> Option<String> {
        let indexes = self
            .adapter
            .indexes(&vector.table, vector.version, &self.cancellation)
            .await
            .ok()?;
        let built_for: Vec<DistanceMetric> = indexes
            .indices
            .iter()
            .filter(|index| index.columns.len() == 1 && index.columns[0] == vector.vector_column)
            .filter_map(index_distance_metric)
            .collect();
        index_metric_mismatch_reason(&vector.vector_column, vector.metric, &built_for)
    }

    fn redacted(&self, error: impl std::fmt::Display) -> String {
        crate::lance_util::redact_adapter_path(&self.adapter, error)
    }
}

impl LabRunner for NativeLabRunner {
    fn run(&mut self, request: LabRunRequest<'_>) -> Result<SearchRun> {
        let runtime = self.runtime.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(current)
                if current.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
            {
                tokio::task::block_in_place(|| runtime.block_on(self.run_async(request)))
            }
            Ok(_) => std::thread::scope(|scope| {
                scope
                    .spawn(|| runtime.block_on(self.run_async(request)))
                    .join()
                    .unwrap_or_else(|_| {
                        Err(RetrievalError::InvalidDomain(
                            "native Search Lab worker thread panicked".into(),
                        ))
                    })
            }),
            Err(_) => runtime.block_on(self.run_async(request)),
        }
    }
}

struct Attempt {
    outcome: SearchOutcome,
    execution: ExecutionMode,
    elapsed: LatencyMeasurement,
    diagnostics: Vec<DiagnosticEvidence>,
}

#[derive(Clone)]
enum NativeRequest {
    Vector(SearchRequest),
    FullText {
        request: FullTextSearchRequest,
        execution: ExecutionMode,
    },
    Hybrid {
        request: HybridSearchRequest,
        execution: ExecutionMode,
    },
}

impl NativeRequest {
    async fn execute(
        &self,
        adapter: &LanceAdapter,
        cancellation: CancellationToken,
    ) -> sqlly_lance::Result<NativeResult> {
        match self {
            Self::Vector(request) => {
                let result = adapter.search(request.clone(), cancellation).await?;
                Ok(NativeResult {
                    schema: result.schema,
                    stream: result.stream,
                    provenance: NativeProvenance::Vector(result.provenance),
                })
            }
            Self::FullText { request, .. } => {
                let result = adapter
                    .search_full_text(request.clone(), cancellation)
                    .await?;
                Ok(NativeResult {
                    schema: result.schema,
                    stream: result.stream,
                    provenance: NativeProvenance::FullText(result.provenance),
                })
            }
            Self::Hybrid { request, .. } => {
                let result = adapter.search_hybrid(request.clone(), cancellation).await?;
                Ok(NativeResult {
                    schema: result.schema,
                    stream: result.stream,
                    provenance: NativeProvenance::Hybrid(result.provenance),
                })
            }
        }
    }

    fn requested_execution(&self) -> ExecutionMode {
        match self {
            Self::Vector(request) => execution_mode(request.mode),
            Self::FullText { execution, .. } | Self::Hybrid { execution, .. } => *execution,
        }
    }

    fn execution_description(&self) -> String {
        match self {
            Self::Vector(request) => format!("{:?}", request.mode),
            Self::FullText { .. } => "FullText".into(),
            Self::Hybrid { request, .. } => {
                format!("HybridRrf with {:?} vector component", request.vector.mode)
            }
        }
    }

    fn version(&self) -> Option<u64> {
        match self {
            Self::Vector(request) => request.version,
            Self::FullText { request, .. } => request.version,
            Self::Hybrid { request, .. } => request.vector.version,
        }
    }

    /// The vector part of a request that asked for approximate search.
    fn approximate_vector(&self) -> Option<&SearchRequest> {
        match self {
            Self::Vector(request) if request.mode == LanceSearchMode::Approximate => Some(request),
            Self::Hybrid { request, .. } if request.vector.mode == LanceSearchMode::Approximate => {
                Some(&request.vector)
            }
            _ => None,
        }
    }

    fn execution_matches(&self, provenance: &NativeProvenance) -> bool {
        match (self, provenance) {
            (Self::Vector(request), NativeProvenance::Vector(provenance)) => {
                provenance.execution == native_execution(request.mode)
            }
            (Self::FullText { .. }, NativeProvenance::FullText(provenance)) => {
                provenance.execution == SearchExecution::FullText
            }
            (Self::Hybrid { request, .. }, NativeProvenance::Hybrid(provenance)) => {
                provenance.execution == SearchExecution::HybridRrf
                    && provenance.vector_execution == native_execution(request.vector.mode)
            }
            _ => false,
        }
    }
}

/// The distance metric a vector index reports in its details
/// (`metric_type`, or `metric` from older writers), if it is one a search
/// can ask for.
fn index_distance_metric(index: &sqlly_lance::IndexMetadata) -> Option<DistanceMetric> {
    let name = index
        .details
        .as_ref()?
        .get("metric_type")
        .or_else(|| index.details.as_ref()?.get("metric"))?
        .as_str()?;
    match name.to_ascii_uppercase().as_str() {
        "L2" | "EUCLIDEAN" => Some(DistanceMetric::L2),
        "COSINE" => Some(DistanceMetric::Cosine),
        "DOT" => Some(DistanceMetric::Dot),
        "HAMMING" => Some(DistanceMetric::Hamming),
        _ => None,
    }
}

fn metric_name(metric: DistanceMetric) -> &'static str {
    match metric {
        DistanceMetric::L2 => "L2",
        DistanceMetric::Cosine => "cosine",
        DistanceMetric::Dot => "dot",
        DistanceMetric::Hamming => "hamming",
    }
}

/// "the vector index on `vec` was built for cosine; this lane asks for L2 …"
/// when the column has vector indexes and none uses the requested metric.
pub(crate) fn index_metric_mismatch_reason(
    column: &str,
    requested: DistanceMetric,
    built_for: &[DistanceMetric],
) -> Option<String> {
    let index_metric = *built_for.first()?;
    if built_for.contains(&requested) {
        return None;
    }
    Some(format!(
        "the vector index on `{column}` was built for {index}; this lane asks for {lane}, so the engine could not use the index for approximate search. Switch the lane's metric to {index}, or run it exactly",
        index = metric_name(index_metric),
        lane = metric_name(requested),
    ))
}

struct NativeResult {
    schema: SchemaRef,
    stream: BatchStream,
    provenance: NativeProvenance,
}

enum NativeProvenance {
    Vector(SearchProvenance),
    FullText(FullTextSearchProvenance),
    Hybrid(HybridSearchProvenance),
}

impl NativeProvenance {
    fn run(&self) -> &sqlly_lance::RunProvenance {
        match self {
            Self::Vector(provenance) => &provenance.run,
            Self::FullText(provenance) => &provenance.run,
            Self::Hybrid(provenance) => &provenance.run,
        }
    }

    fn execution(&self) -> SearchExecution {
        match self {
            Self::Vector(provenance) => provenance.execution,
            Self::FullText(provenance) => provenance.execution,
            Self::Hybrid(provenance) => provenance.execution,
        }
    }

    fn score(&self) -> ScoreEvidence<'_> {
        match self {
            Self::Vector(provenance) => ScoreEvidence {
                column: &provenance.score.column,
                kind: provenance.score.kind,
                smaller_is_better: provenance.score.smaller_is_better,
                metric: Some(provenance.score.metric),
            },
            Self::FullText(provenance) => ScoreEvidence {
                column: &provenance.score.column,
                kind: provenance.score.kind,
                smaller_is_better: provenance.score.smaller_is_better,
                metric: None,
            },
            Self::Hybrid(provenance) => ScoreEvidence {
                column: &provenance.score.column,
                kind: provenance.score.kind,
                smaller_is_better: provenance.score.smaller_is_better,
                metric: Some(provenance.score.metric),
            },
        }
    }

    fn as_json(&self) -> Value {
        match self {
            Self::Vector(provenance) => json!(provenance),
            Self::FullText(provenance) => json!(provenance),
            Self::Hybrid(provenance) => json!(provenance),
        }
    }
}

struct ScoreEvidence<'a> {
    column: &'a str,
    kind: ScoreKind,
    smaller_is_better: bool,
    metric: Option<DistanceMetric>,
}

struct ResultColumns {
    id: usize,
    score: usize,
    hybrid: Option<HybridColumns>,
}

impl ResultColumns {
    fn new(
        schema: &SchemaRef,
        id_column: &str,
        provenance: &NativeProvenance,
    ) -> std::result::Result<Self, String> {
        let score = provenance.score();
        let id = schema.index_of(id_column).map_err(|error| {
            format!("the search result is missing its declared ID column: {error}")
        })?;
        let score_index = schema.index_of(score.column).map_err(|error| {
            format!("the search result is missing its declared score column: {error}")
        })?;
        let hybrid = match provenance {
            NativeProvenance::Hybrid(provenance) => Some(HybridColumns {
                row_id: required_column(schema, "_rowid")?,
                vector_rank: required_column(schema, &provenance.fusion.vector_rank_column)?,
                full_text_rank: required_column(schema, &provenance.fusion.full_text_rank_column)?,
                vector_score: required_column(schema, &provenance.fusion.vector_score_column)?,
                full_text_score: required_column(
                    schema,
                    &provenance.fusion.full_text_score_column,
                )?,
            }),
            _ => None,
        };
        Ok(Self {
            id,
            score: score_index,
            hybrid,
        })
    }
}

struct HybridColumns {
    row_id: usize,
    vector_rank: usize,
    full_text_rank: usize,
    vector_score: usize,
    full_text_score: usize,
}
