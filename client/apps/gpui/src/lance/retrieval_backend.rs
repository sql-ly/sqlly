use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use sqlly_core::ConnectionProfile;
use sqlly_lance::{
    CancellationToken, DataType, LanceAdapter, SchemaMetadata, SqlRequest, SqlTable,
};
use sqlly_retrieval::detective::DetectiveCase;
use sqlly_retrieval::lab::{
    ExperimentPreset, ExperimentResult, ExperimentSpec, execute_experiment,
};
use sqlly_retrieval::{
    CorpusEmbeddingRef, DatasetId, DatasetRef, DatasetSelector, EmbeddingSpaceId, EngineProvenance,
    EvaluationSuite, ExecutionMode, JudgedQuery, LatencyMeasurement, Modality, ModelId, ModelRef,
    QueryId, RecordId, ResolvedDataset, RunId, RunProvenance, SearchHit, SearchOutcome, SearchRun,
    SuiteId, VectorNormalization,
};
use sqlly_services::ingestion::{EmbeddingConfig, ProviderKind, resolve_embedder};
use sqlly_services::retrieval_lab::detective::diagnose_lance;
use sqlly_services::retrieval_lab::lab::NativeLabRunner;
use sqlly_services::retrieval_lab::query_input::QueryEmbedder;

use super::backend::{BackendError, BackendResult, SearchRows, TableRows};
use super::detective::{
    CounterfactualRequest, DetectiveBackend, DetectiveDiagnosis, DetectiveQuerySource,
    DetectiveSearchRequest, ResolvedDetectiveQuery, VectorQueryTemplate,
};
use super::search_lab::{EmbedderKind, EmbedderSettings, PromotionReceipt, SearchLabBackend};
use super::view_model::LanceErrorKind;

pub struct NativeRetrievalBackend {
    adapter: LanceAdapter,
    id_column: String,
}

impl NativeRetrievalBackend {
    pub fn new(adapter: LanceAdapter, id_column: impl Into<String>) -> Self {
        Self {
            adapter,
            id_column: id_column.into(),
        }
    }

    pub fn adapter(&self) -> &LanceAdapter {
        &self.adapter
    }

    fn runner(&self, cancellation: CancellationToken) -> BackendResult<NativeLabRunner> {
        NativeLabRunner::new(
            &self.adapter,
            self.id_column.clone(),
            cancellation,
            crate::tokio_handle(),
        )
        .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))
    }

    async fn search(
        &self,
        request: DetectiveSearchRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<SearchRun> {
        let query = judged_query(&request.config, request.query_id.clone());
        self.runner(cancellation)?
            .run_async(sqlly_retrieval::LabRunRequest {
                lane_id: "detective",
                query: &query,
                config: &request.config,
                resolved_dataset: &request.resolved_dataset,
                execution: sqlly_retrieval::ExecutionPolicy::warm(1),
            })
            .await
            .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))
    }

    async fn expected_record(
        &self,
        case: &DetectiveCase,
        cancellation: &CancellationToken,
    ) -> BackendResult<TableRows> {
        let target = case.target();
        let table = case.original_run().config().dataset.table.clone();
        let version = case.original_run().resolved_dataset().version;
        let sql = format!(
            "SELECT * FROM {} WHERE CAST({} AS VARCHAR) = {} LIMIT 2",
            quote_identifier("__sqlly_expected_record"),
            quote_identifier(&target.id_column),
            quote_literal(target.record_id.as_str()),
        );
        let result = self
            .adapter
            .execute_sql(
                SqlRequest::new(
                    sql,
                    vec![SqlTable {
                        table,
                        alias: Some("__sqlly_expected_record".into()),
                        version: Some(version),
                    }],
                ),
                cancellation.clone(),
            )
            .await
            .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))?;
        let columns = result
            .schema
            .fields()
            .iter()
            .map(|field| sqlly_engines::lance::arrow::result_column(field))
            .collect::<Vec<_>>();
        let mut stream = result.stream;
        let mut rows = Vec::new();
        while let Some(batch) = futures::StreamExt::next(&mut stream).await {
            let batch = batch
                .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))?;
            for row in 0..batch.num_rows() {
                rows.push(sqlly_engines::lance::arrow::row_values(&batch, row));
            }
        }
        Ok(TableRows {
            columns,
            rows,
            resolved_version: version,
        })
    }
}

#[async_trait::async_trait]
impl DetectiveBackend for NativeRetrievalBackend {
    fn default_id_column(&self) -> Option<String> {
        Some(self.id_column.clone())
    }

    async fn search(
        &self,
        request: DetectiveSearchRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<SearchRun> {
        self.search(request, cancellation).await
    }

    async fn diagnose(
        &self,
        case: DetectiveCase,
        cancellation: CancellationToken,
    ) -> BackendResult<DetectiveDiagnosis> {
        let expected_record = self.expected_record(&case, &cancellation).await?;
        let report = diagnose_lance(&self.adapter, case, cancellation)
            .await
            .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))?;
        Ok(DetectiveDiagnosis {
            report,
            expected_record: Some(expected_record),
        })
    }

    async fn resolve_query(
        &self,
        source: DetectiveQuerySource,
        template: VectorQueryTemplate,
        cancellation: CancellationToken,
    ) -> BackendResult<ResolvedDetectiveQuery> {
        self.resolve_detective_query(source, &template, &cancellation)
            .await
    }

    async fn counterfactual(
        &self,
        request: CounterfactualRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<SearchRun> {
        self.search(
            DetectiveSearchRequest {
                query_id: request.query_id,
                config: request.config,
                resolved_dataset: request.resolved_dataset,
            },
            cancellation,
        )
        .await
    }

    async fn filter_acceptance(
        &self,
        case: DetectiveCase,
        filters: Vec<String>,
        cancellation: CancellationToken,
    ) -> BackendResult<sqlly_services::retrieval_lab::detective::TargetFilterAcceptance> {
        sqlly_services::retrieval_lab::detective::target_filter_acceptance(
            &self.adapter,
            &case,
            &filters,
            cancellation,
        )
        .await
        .map_err(|error| BackendError::new(LanceErrorKind::Failed, error))
    }
}

#[async_trait::async_trait]
impl SearchLabBackend for NativeRetrievalBackend {
    async fn execute(
        &self,
        spec: ExperimentSpec,
        embedder: Option<EmbedderSettings>,
        cancellation: CancellationToken,
    ) -> BackendResult<ExperimentResult> {
        let mut runner = self.runner(cancellation)?;
        if let Some(settings) = embedder {
            runner = runner.with_query_embedder(query_embedder(&settings).await?);
        }
        crate::tokio_handle()
            .spawn_blocking(move || execute_experiment(&spec, &mut runner))
            .await
            .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))?
            .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))
    }

    async fn promote(
        &self,
        preset: ExperimentPreset,
        _cancellation: CancellationToken,
    ) -> BackendResult<PromotionReceipt> {
        let name = preset.name().to_owned();
        let fingerprint = preset.fingerprint().to_owned();
        let directory = preset_directory().map_err(io_error)?;
        std::fs::create_dir_all(&directory).map_err(io_error)?;
        let short_fingerprint: String = fingerprint.chars().take(16).collect();
        let path = directory.join(format!(
            "{}-{}.json",
            safe_filename(&name),
            short_fingerprint
        ));
        let body = preset
            .to_json_pretty()
            .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))?;
        if path.exists() {
            let existing = std::fs::read_to_string(&path).map_err(io_error)?;
            if existing.replace("\r\n", "\n") != body.replace("\r\n", "\n") {
                return Err(BackendError::deferred(
                    LanceErrorKind::Failed,
                    crate::localization::deferred_text("lance.retrieval_backend.preset_conflict"),
                ));
            }
        } else {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            let mut file = options.open(&path).map_err(io_error)?;
            file.write_all(body.as_bytes()).map_err(io_error)?;
            file.sync_all().map_err(io_error)?;
        }
        Ok(PromotionReceipt { name, fingerprint })
    }

    async fn full_text_fields(
        &self,
        table: String,
        version: u64,
        cancellation: CancellationToken,
    ) -> BackendResult<Vec<String>> {
        let indexes = self
            .adapter
            .indexes(&table, Some(version), &cancellation)
            .await
            .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))?;
        Ok(super::search_lab::full_text_index_fields(&indexes))
    }

    async fn vector_index_metrics(
        &self,
        table: String,
        version: u64,
        cancellation: CancellationToken,
    ) -> BackendResult<Vec<(String, sqlly_retrieval::VectorMetric)>> {
        use super::search_playground::model::{IndexMetric, is_vector_index, vector_index_metric};
        let indexes = self
            .adapter
            .indexes(&table, Some(version), &cancellation)
            .await
            .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))?;
        Ok(indexes
            .indices
            .iter()
            .filter(|index| index.columns.len() == 1 && is_vector_index(index))
            .filter_map(|index| match vector_index_metric(index) {
                IndexMetric::Known(metric) => Some((
                    index.columns[0].clone(),
                    match metric {
                        sqlly_lance::DistanceMetric::L2 => sqlly_retrieval::VectorMetric::Euclidean,
                        sqlly_lance::DistanceMetric::Cosine => {
                            sqlly_retrieval::VectorMetric::Cosine
                        }
                        sqlly_lance::DistanceMetric::Dot => {
                            sqlly_retrieval::VectorMetric::DotProduct
                        }
                        sqlly_lance::DistanceMetric::Hamming => {
                            sqlly_retrieval::VectorMetric::Hamming
                        }
                    },
                )),
                IndexMetric::Other(_) | IndexMetric::Unreported => None,
            })
            .collect())
    }
}

/// Where a query embedding provider runs, read from the same `SQLLY_*`
/// settings ingestion uses. A non-loopback host is network inference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingEndpoint {
    pub base_url: String,
    pub local: bool,
}

pub fn embedding_endpoint(kind: EmbedderKind) -> Option<EmbeddingEndpoint> {
    let base_url = match kind {
        EmbedderKind::None => return None,
        EmbedderKind::Ollama => sqlly_ai::ollama::OllamaConfig::from_env().base_url,
        EmbedderKind::Mlx => sqlly_ai::mlx::MlxSidecarConfig::from_env().base_url,
        EmbedderKind::OpenAi => sqlly_ai::openai_embed::OpenAiEmbedConfig::from_env().base_url,
        EmbedderKind::AzureOpenAi => {
            sqlly_services::embedding_profiles::EmbeddingProviderKind::AzureOpenAi
                .default_base_url()
                .to_owned()
        }
        EmbedderKind::Voyage => sqlly_services::embedding_profiles::EmbeddingProviderKind::Voyage
            .default_base_url()
            .to_owned(),
        EmbedderKind::Vllm => sqlly_services::embedding_profiles::EmbeddingProviderKind::Vllm
            .default_base_url()
            .to_owned(),
    };
    Some(endpoint_from_url(base_url))
}

pub fn endpoint_from_url(base_url: String) -> EmbeddingEndpoint {
    let host = url::Url::parse(&base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default();
    let local = matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]");
    EmbeddingEndpoint { base_url, local }
}

pub fn embedding_endpoint_for_settings(settings: &EmbedderSettings) -> Option<EmbeddingEndpoint> {
    if let Some(url) = settings
        .endpoint_override
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
    {
        return Some(endpoint_from_url(url.to_owned()));
    }
    embedding_endpoint(settings.kind)
}

/// Connect the configured provider for the frozen query model. A remote
/// endpoint is refused before any connection unless the user opted in.
/// Returns the provider and whether it runs on this machine.
async fn connect_query_provider(
    settings: &EmbedderSettings,
) -> BackendResult<(sqlly_ai::catalog::DynEmbeddingProvider, bool)> {
    if let Some(profile_id) = settings.profile_id.as_deref() {
        let store = sqlly_services::embedding_profiles::EmbeddingProfileStore::open_default()
            .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))?;
        let profile = store.get(profile_id).ok_or_else(|| {
            BackendError::new(
                LanceErrorKind::Failed,
                format!("Saved embedding profile `{profile_id}` was not found."),
            )
        })?;
        let local = profile.is_local_endpoint();
        if !local && !settings.network_opt_in {
            return Err(BackendError::deferred(
                LanceErrorKind::PermissionDenied,
                crate::localization::deferred(
                    "lance.retrieval_backend.remote_endpoint_blocked",
                    &[("endpoint", &profile.endpoint)],
                ),
            ));
        }
        let provider = store
            .resolve_provider(profile_id, settings.network_opt_in)
            .await
            .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))?;
        return Ok((provider, local));
    }
    if let Some(provider_kind) = settings.kind.to_provider_kind()
        && let Some(endpoint_url) = settings
            .endpoint_override
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
    {
        let endpoint = endpoint_from_url(endpoint_url.to_owned());
        if !endpoint.local && !settings.network_opt_in {
            return Err(BackendError::deferred(
                LanceErrorKind::PermissionDenied,
                crate::localization::deferred(
                    "lance.retrieval_backend.remote_endpoint_blocked",
                    &[("endpoint", &endpoint.base_url)],
                ),
            ));
        }
        let mut profile = sqlly_services::embedding_profiles::EmbeddingProfile::from_preset(
            provider_kind,
            "adhoc",
        );
        profile.endpoint = endpoint_url.to_owned();
        profile.model = settings.model.provider_model_id.clone();
        profile.dimensions = Some(settings.model.dimensions);
        let provider = profile
            .to_resolved_embedder_config(None)
            .connect()
            .await
            .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))?;
        return Ok((provider, endpoint.local));
    }
    let (provider, endpoint) = match (settings.kind, embedding_endpoint(settings.kind)) {
        (EmbedderKind::Ollama, Some(endpoint)) => (ProviderKind::Ollama, endpoint),
        (EmbedderKind::Mlx, Some(endpoint)) => (ProviderKind::Mlx, endpoint),
        (
            EmbedderKind::OpenAi
            | EmbedderKind::AzureOpenAi
            | EmbedderKind::Voyage
            | EmbedderKind::Vllm,
            Some(endpoint),
        ) => (ProviderKind::OpenAi, endpoint),
        _ => {
            return Err(BackendError::deferred(
                LanceErrorKind::Unsupported,
                crate::localization::deferred_text(
                    "lance.retrieval_backend.no_embedder_configured",
                ),
            ));
        }
    };
    if !endpoint.local && !settings.network_opt_in {
        return Err(BackendError::deferred(
            LanceErrorKind::PermissionDenied,
            crate::localization::deferred(
                "lance.retrieval_backend.remote_endpoint_blocked",
                &[("endpoint", &endpoint.base_url)],
            ),
        ));
    }
    let model = &settings.model;
    let config = EmbeddingConfig {
        provider,
        model: model.provider_model_id.clone(),
        revision: model.revision.clone(),
        dimensions: model.dimensions,
        batch_size: 1,
        concurrency: 1,
        max_input_tokens: None,
        retry: Default::default(),
        cost: Default::default(),
        budget: Default::default(),
    };
    let resolved = resolve_embedder(&config, settings.network_opt_in)
        .await
        .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))?;
    Ok((resolved.provider, endpoint.local))
}

async fn query_embedder(settings: &EmbedderSettings) -> BackendResult<QueryEmbedder> {
    let (provider, local) = connect_query_provider(settings).await?;
    Ok(if local {
        QueryEmbedder::local(provider, settings.model.clone())
    } else {
        QueryEmbedder::remote(provider, settings.model.clone(), settings.network_opt_in)
    })
}

/// Embed one query text with the frozen model's own provider. Returns the
/// vector and whether the provider runs on this machine. A provider that
/// reports a different model than the frozen one is refused.
pub async fn embed_text(
    settings: &EmbedderSettings,
    text: &str,
) -> BackendResult<(Vec<f32>, bool)> {
    let model = &settings.model;
    let (provider, local) = connect_query_provider(settings).await?;
    if settings.profile_id.is_none()
        && model.revision != "adhoc"
        && provider.provider_id() != model.provider
    {
        return Err(BackendError::deferred(
            LanceErrorKind::Failed,
            crate::localization::deferred(
                "lance.retrieval_backend.provider_mismatch",
                &[
                    ("actual", provider.provider_id()),
                    ("expected", model.provider.as_str()),
                ],
            ),
        ));
    }
    let vector = provider
        .embed_one(text, Some(&model.provider_model_id))
        .await
        .map_err(|error| {
            BackendError::deferred(
                LanceErrorKind::Failed,
                crate::localization::deferred(
                    "lance.retrieval_backend.query_embedding_failed",
                    &[("error", error.to_string())],
                ),
            )
        })?;
    Ok((vector, local))
}

impl NativeRetrievalBackend {
    /// Turn a Detective text or row query into the raw vector the diagnosis
    /// freezes, with measured evidence of how it was obtained.
    async fn resolve_detective_query(
        &self,
        source: DetectiveQuerySource,
        template: &VectorQueryTemplate,
        cancellation: &CancellationToken,
    ) -> BackendResult<ResolvedDetectiveQuery> {
        let model = &template.model;
        let failed = |message: String| BackendError::new(LanceErrorKind::Failed, message);
        let (vector, evidence) = match source {
            DetectiveQuerySource::Text { text, embedder } => {
                if &embedder.model != model {
                    return Err(BackendError::deferred(
                        LanceErrorKind::Failed,
                        crate::localization::deferred_text(
                            "lance.retrieval_backend.embedder_model_mismatch",
                        ),
                    ));
                }
                let started = std::time::Instant::now();
                let (vector, local) = embed_text(&embedder, &text).await?;
                let nanos = started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
                let vector: Vec<f64> = vector.into_iter().map(f64::from).collect();
                let evidence = serde_json::json!({
                    "input": "text_to_vector",
                    "provider": model.provider,
                    "provider_model_id": model.provider_model_id,
                    "revision": model.revision,
                    "location": if local { "local" } else { "remote" },
                    "external_calls": if local { 0 } else { 1 },
                    "embedding_nanos": nanos,
                });
                (vector, evidence)
            }
            DetectiveQuerySource::Row {
                record_id,
                id_column,
            } => {
                let version = template.resolved_dataset.version;
                let vector = sqlly_services::retrieval_lab::query_input::row_vector(
                    &self.adapter,
                    &template.dataset.table,
                    version,
                    &id_column,
                    &template.vector_column,
                    &RecordId::from(record_id.clone()),
                    cancellation,
                )
                .await
                .map_err(failed)?;
                let evidence = serde_json::json!({
                    "input": "similar_to_row",
                    "source_record_id": record_id,
                    "id_column": id_column,
                    "dataset_version": version,
                    "vector_field": template.vector_column,
                });
                (vector, evidence)
            }
        };
        if vector.len() != model.dimensions {
            return Err(BackendError::deferred(
                LanceErrorKind::Failed,
                crate::localization::deferred(
                    "lance.retrieval_backend.vector_dimension_mismatch",
                    &[
                        ("actual", vector.len().to_string()),
                        ("expected", model.dimensions.to_string()),
                    ],
                ),
            ));
        }
        if let Some(index) = vector.iter().position(|value| !value.is_finite()) {
            return Err(BackendError::deferred(
                LanceErrorKind::Failed,
                crate::localization::deferred(
                    "lance.retrieval_backend.vector_non_finite",
                    &[("index", index.to_string())],
                ),
            ));
        }
        let mut evidence = evidence;
        evidence["dimensions"] = serde_json::json!(vector.len());
        Ok(ResolvedDetectiveQuery { vector, evidence })
    }
}

fn judged_query(config: &sqlly_retrieval::SearchConfig, id: QueryId) -> JudgedQuery {
    JudgedQuery::new(
        id,
        config.dataset.id.clone(),
        config.input.clone(),
        config.top_k,
    )
}

pub fn search_run_from_native(
    config: sqlly_retrieval::SearchConfig,
    resolved_dataset: ResolvedDataset,
    result: SearchRows,
    id_column: &str,
) -> BackendResult<SearchRun> {
    let hits = result
        .table
        .rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let id = result
                .table
                .columns
                .iter()
                .position(|column| column.name == id_column)
                .and_then(|index| row.get(index))
                .ok_or_else(|| {
                    BackendError::deferred(
                        LanceErrorKind::Failed,
                        crate::localization::deferred_text(
                            "lance.retrieval_backend.missing_stable_id_column",
                        ),
                    )
                })?;
            let id = match id {
                sqlly_core::CellValue::String(value) => value.clone(),
                sqlly_core::CellValue::I64(value) => value.to_string(),
                sqlly_core::CellValue::F64(value) if value.is_finite() => value.to_string(),
                other => {
                    return Err(BackendError::deferred(
                        LanceErrorKind::Failed,
                        crate::localization::deferred(
                            "lance.retrieval_backend.unsupported_stable_id",
                            &[("row", index.to_string()), ("value", format!("{other:?}"))],
                        ),
                    ));
                }
            };
            let score = result
                .table
                .columns
                .iter()
                .position(|column| column.name == result.provenance.score.column)
                .and_then(|index| row.get(index))
                .and_then(|value| match value {
                    sqlly_core::CellValue::F64(value) if value.is_finite() => Some(*value),
                    sqlly_core::CellValue::I64(value) => Some(*value as f64),
                    _ => None,
                });
            Ok(SearchHit::new(RecordId::from(id), score))
        })
        .collect::<BackendResult<Vec<_>>>()?;
    let execution = match result.provenance.execution {
        sqlly_lance::SearchExecution::Exact => ExecutionMode::Exact,
        sqlly_lance::SearchExecution::Ann => ExecutionMode::Approximate,
        sqlly_lance::SearchExecution::FullText
        | sqlly_lance::SearchExecution::HybridRrf
        | sqlly_lance::SearchExecution::Unknown => {
            return Err(BackendError::deferred(
                LanceErrorKind::Unknown,
                crate::localization::deferred_text(
                    "lance.retrieval_backend.unknown_execution_mode",
                ),
            ));
        }
    };
    let mut provenance = EngineProvenance::new(
        result.provenance.run.backend.to_string(),
        result
            .provenance
            .run
            .sdk
            .lancedb
            .clone()
            .unwrap_or_else(|| result.provenance.run.sdk.lance.clone()),
        "sqlly-lance",
        "native-workbench",
        execution,
    );
    provenance.sample_count = Some(1);
    SearchRun::new(
        RunId::from(CURRENT_SEARCH_QUERY_ID),
        QueryId::from(CURRENT_SEARCH_QUERY_ID),
        config,
        resolved_dataset,
        RunProvenance::Engine(provenance),
        Some(LatencyMeasurement::measured(
            result
                .elapsed_ms
                .saturating_mul(1_000_000)
                .min(u64::MAX as u128) as u64,
        )),
        SearchOutcome::succeeded(hits),
        Vec::new(),
    )
    .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))
}

pub fn retrieval_model(schema: &SchemaMetadata, vector_column: &str) -> BackendResult<ModelRef> {
    let candidate = schema
        .vector_candidates
        .iter()
        .find(|candidate| candidate.path == vector_column)
        .ok_or_else(|| {
            BackendError::deferred(
                LanceErrorKind::Unsupported,
                crate::localization::deferred(
                    "lance.retrieval_backend.not_float32_vector_column",
                    &[("column", vector_column)],
                ),
            )
        })?;
    let metadata = &candidate.metadata;
    let model_id = metadata
        .get("embedding.model")
        .cloned()
        .unwrap_or_else(|| "unverified-precomputed-vector".into());
    let revision = metadata
        .get("embedding.revision")
        .cloned()
        .unwrap_or_else(|| "unknown".into());
    let space = metadata
        .get("embedding.space")
        .cloned()
        .unwrap_or_else(|| format!("unverified:{}:{}", schema.table, candidate.path));
    Ok(ModelRef::new(
        ModelId::from(format!("{model_id}:{revision}")),
        metadata
            .get("embedding.provider")
            .cloned()
            .unwrap_or_else(|| "precomputed".into()),
        model_id,
        revision,
        Modality::Text,
        candidate.dimensions,
        VectorNormalization::Unknown,
        EmbeddingSpaceId::from(space),
    ))
}

pub fn resolved_dataset_for_schema(
    profile: &ConnectionProfile,
    table: &str,
    version: u64,
    schema: &SchemaMetadata,
    model: &ModelRef,
    vector_column: &str,
) -> ResolvedDataset {
    let fingerprint = format!(
        "{}:{}:{}",
        profile.id.0,
        version,
        schema.arrow_schema.fields().len()
    );
    ResolvedDataset::new(
        DatasetId::from(format!("{}:{table}", profile.id.0)),
        version,
    )
    .with_corpus(
        vector_column,
        CorpusEmbeddingRef::new(model.clone(), fingerprint),
    )
}

pub fn dataset_ref(profile: &ConnectionProfile, table: &str, version: u64) -> DatasetRef {
    DatasetRef::new(
        DatasetId::from(format!("{}:{table}", profile.id.0)),
        sqlly_retrieval::ConnectionId::new(profile.id.0.to_string()),
        table,
        DatasetSelector::Version(version),
    )
}

pub fn default_id_column(schema: &SchemaMetadata) -> Option<String> {
    if schema.arrow_schema.field_with_name("id").is_ok() {
        return Some("id".into());
    }
    schema.arrow_schema.fields().iter().find_map(|field| {
        matches!(
            field.data_type(),
            DataType::Int8
                | DataType::Int16
                | DataType::Int32
                | DataType::Int64
                | DataType::UInt8
                | DataType::UInt16
                | DataType::UInt32
                | DataType::UInt64
                | DataType::Utf8
                | DataType::LargeUtf8
                | DataType::Utf8View
        )
        .then(|| field.name().clone())
    })
}

/// The query id of the search run from the Search tab. It is stored in
/// suites and judgments, so it stays fixed; [`query_display_name`] is what
/// the user sees.
pub const CURRENT_SEARCH_QUERY_ID: &str = "lance.current_search";

/// The stored name of the one-query suite built from the current search.
/// Fixed (it is saved with the suite); [`suite_display_name`] translates it.
pub const CURRENT_SEARCH_SUITE_NAME: &str = "Current search";

/// A query id as shown in grids and pickers: the current search's internal
/// id reads as "Current search" in the UI language, others are the user's
/// own ids and stay as they are. UI thread only.
pub fn query_display_name(query_id: &str) -> String {
    if query_id == CURRENT_SEARCH_QUERY_ID {
        crate::localization::text("lance.search_lab.current_search_query")
    } else {
        query_id.to_owned()
    }
}

/// A suite name as shown: the current-search suite's stored name in the UI
/// language, any other (user-chosen) name as it is. UI thread only.
pub fn suite_display_name(name: &str) -> String {
    if name == CURRENT_SEARCH_SUITE_NAME {
        crate::localization::text("lance.search_lab.current_search_suite")
    } else {
        name.to_owned()
    }
}

pub fn suite_for_run(run: &SearchRun) -> EvaluationSuite {
    let query = JudgedQuery::new(
        run.query_id().clone(),
        run.config().dataset.id.clone(),
        run.config().input.clone(),
        run.config().top_k,
    );
    EvaluationSuite::new(
        SuiteId::from("lance.current_suite"),
        CURRENT_SEARCH_SUITE_NAME,
        vec![query],
    )
}

pub(super) fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

pub(super) fn quote_literal(literal: &str) -> String {
    format!("'{}'", literal.replace('\'', "''"))
}

fn safe_filename(name: &str) -> String {
    let mut result: String = name
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
        .take(64)
        .collect();
    if result.is_empty() {
        result.push_str("preset");
    }
    result
}

/// Where promoted Search Lab experiment presets are saved.
pub fn preset_directory() -> std::io::Result<PathBuf> {
    Ok(dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("SQLLY")
        .join("retrieval-presets"))
}

fn io_error(error: std::io::Error) -> BackendError {
    let kind = if error.kind() == std::io::ErrorKind::PermissionDenied {
        LanceErrorKind::PermissionDenied
    } else {
        LanceErrorKind::Failed
    };
    BackendError::new(kind, error.to_string())
}

/// The error for opening the retrieval tools on a profile that is not
/// Lance or LanceDB, in English: this check runs off the UI thread. The
/// view makes the same check on the UI thread first and shows the
/// translated text (`NOT_LANCE_PROFILE_KEY`), so this is a backstop.
pub fn not_lance_profile_error() -> BackendError {
    BackendError::new(
        LanceErrorKind::Unsupported,
        crate::localization::deferred_text(NOT_LANCE_PROFILE_KEY)
            .fallback()
            .to_owned(),
    )
}

pub const NOT_LANCE_PROFILE_KEY: &str = "lance.search_lab.requires_lance_profile";

pub async fn native_backend(
    profile: &ConnectionProfile,
    id_column: &str,
) -> BackendResult<Arc<NativeRetrievalBackend>> {
    if !profile.database_type.is_lance() {
        return Err(not_lance_profile_error());
    }
    let adapter = super::management_backend::open_read_adapter(profile, &CancellationToken::new())
        .await
        .map_err(|error| {
            let kind = match error {
                super::management_backend::ManagementError::Cancelled => LanceErrorKind::Cancelled,
                super::management_backend::ManagementError::PermissionDenied(_)
                | super::management_backend::ManagementError::Detected {
                    class: super::management_backend::DetectedClass::PermissionDenied,
                    ..
                } => LanceErrorKind::PermissionDenied,
                _ => LanceErrorKind::Failed,
            };
            BackendError::new(
                kind,
                crate::lance::management::management_error_message(&error),
            )
        })?;
    Ok(Arc::new(NativeRetrievalBackend::new(adapter, id_column)))
}
