//! Query-vector resolution for the text-to-vector and similar-to-row search
//! modes (spec 6.7). Text is embedded only by an explicitly configured
//! provider whose model matches the frozen query model; a provider that runs
//! off this machine also needs an explicit network opt-in. A similar-to-row
//! search reads the stored vector of exactly one row by stable ID at the
//! pinned version.

use std::collections::BTreeMap;
use std::time::Instant;

use arrow_array::{Array, FixedSizeListArray, Float32Array};
use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlly_ai::catalog::{DynEmbeddingProvider, EmbeddingError, EmbeddingProvider};
use sqlly_lance::{CancellationToken, LanceAdapter, SqlRequest, SqlTable};
use sqlly_retrieval::{
    ExternalUsage, ModelRef, RecordId, Result, RetrievalError, SearchConfig, SearchInput,
    SearchMode,
};

const SOURCE_ALIAS: &str = "__sqlly_query_source";

/// Where an embedding provider computes vectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderLocation {
    /// On this machine (a local model, a localhost sidecar, or a fixture).
    Local,
    /// A network service; the query text leaves the machine.
    Remote,
}

/// An explicitly configured query embedder. Nothing in the lab embeds text
/// unless one of these is attached.
#[derive(Clone)]
pub struct QueryEmbedder {
    provider: DynEmbeddingProvider,
    model: ModelRef,
    location: ProviderLocation,
    network_opt_in: bool,
}

impl QueryEmbedder {
    /// `model` must describe exactly what `provider` produces; searches whose
    /// frozen query model differs are refused rather than embedded.
    pub fn local(provider: DynEmbeddingProvider, model: ModelRef) -> Self {
        Self {
            provider,
            model,
            location: ProviderLocation::Local,
            network_opt_in: false,
        }
    }

    /// A network provider. Embedding is refused unless `network_opt_in` is
    /// true (the user's explicit consent to send query text).
    pub fn remote(provider: DynEmbeddingProvider, model: ModelRef, network_opt_in: bool) -> Self {
        Self {
            provider,
            model,
            location: ProviderLocation::Remote,
            network_opt_in,
        }
    }

    pub fn model(&self) -> &ModelRef {
        &self.model
    }

    pub fn location(&self) -> ProviderLocation {
        self.location
    }
}

/// The vector a non-raw search mode will use, and how it was obtained.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedQueryVector {
    pub vector: Vec<f64>,
    /// Diagnostic payload for the `query.vector_source` evidence.
    pub evidence: Value,
    /// External usage incurred (empty for local providers and row lookups).
    pub usage: Vec<ExternalUsage>,
    /// Similar-to-row: the source row to drop from results, when requested.
    pub exclude: Option<RecordId>,
}

pub(super) async fn resolve_query_vector(
    config: &SearchConfig,
    embedder: Option<&QueryEmbedder>,
    adapter: &LanceAdapter,
    id_column: &str,
    version: u64,
    cancellation: &CancellationToken,
) -> Result<Option<ResolvedQueryVector>> {
    match (config.mode, &config.input) {
        (SearchMode::TextToVector, SearchInput::Text(text)) => {
            let embedder = embedder.ok_or_else(|| {
                invalid("text-to-vector search needs an explicitly configured embedding provider; none is attached")
            })?;
            embed_text(config, embedder, text).await.map(Some)
        }
        (SearchMode::SimilarToRow, SearchInput::SimilarToRow(record_id)) => {
            let vector_field = config
                .vector_field
                .as_deref()
                .ok_or_else(|| invalid("similar-to-row search requires a vector field"))?;
            let vector = row_vector(
                adapter,
                &config.dataset.table,
                version,
                id_column,
                vector_field,
                record_id,
                cancellation,
            )
            .await
            .map_err(RetrievalError::InvalidDomain)?;
            let expected = config.model.as_ref().map(|model| model.dimensions);
            if expected != Some(vector.len()) {
                return Err(invalid(format!(
                    "row `{record_id}` has a {}-dimensional vector; the query model declares {}",
                    vector.len(),
                    expected.unwrap_or(0)
                )));
            }
            Ok(Some(ResolvedQueryVector {
                evidence: json!({
                    "input": "similar_to_row",
                    "source_record_id": record_id,
                    "dataset_version": version,
                    "vector_field": vector_field,
                    "dimensions": vector.len(),
                    "vector_sha256": vector_sha256(&vector),
                    "exclude_source_row": config.exclude_source_row,
                }),
                vector,
                usage: Vec::new(),
                exclude: config.exclude_source_row.then(|| record_id.clone()),
            }))
        }
        _ => Ok(None),
    }
}

async fn embed_text(
    config: &SearchConfig,
    embedder: &QueryEmbedder,
    text: &str,
) -> Result<ResolvedQueryVector> {
    if embedder.location == ProviderLocation::Remote && !embedder.network_opt_in {
        return Err(invalid(
            "the configured embedding provider is remote and network inference was not opted in",
        ));
    }
    let frozen = config
        .model
        .as_ref()
        .ok_or_else(|| invalid("text-to-vector search requires a query model"))?;
    if frozen != &embedder.model {
        return Err(invalid(
            "the configured embedding provider's model differs from the search's frozen query model; vectors from different models are never compared",
        ));
    }
    if embedder.provider.provider_id() != embedder.model.provider {
        return Err(invalid(format!(
            "provider `{}` does not match the declared model provider `{}`",
            embedder.provider.provider_id(),
            embedder.model.provider
        )));
    }
    let started = Instant::now();
    let vector = embedder
        .provider
        .embed_one(text, Some(&embedder.model.provider_model_id))
        .await
        .map_err(|error| invalid(format!("query embedding failed: {error}")))?;
    let elapsed = started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
    if vector.len() != embedder.model.dimensions {
        return Err(invalid(format!(
            "the provider returned {} dimensions; the model declares {}",
            vector.len(),
            embedder.model.dimensions
        )));
    }
    if let Some(index) = vector.iter().position(|value| !value.is_finite()) {
        return Err(invalid(format!(
            "the provider returned a non-finite value at index {index}"
        )));
    }
    let vector: Vec<f64> = vector.into_iter().map(f64::from).collect();
    let usage = match embedder.location {
        ProviderLocation::Local => Vec::new(),
        ProviderLocation::Remote => vec![ExternalUsage::calls(
            &embedder.model.provider,
            &embedder.model.provider_model_id,
            1,
        )],
    };
    Ok(ResolvedQueryVector {
        evidence: json!({
            "input": "text_to_vector",
            "provider": embedder.model.provider,
            "provider_model_id": embedder.model.provider_model_id,
            "revision": embedder.model.revision,
            "location": match embedder.location {
                ProviderLocation::Local => "local",
                ProviderLocation::Remote => "remote",
            },
            "dimensions": vector.len(),
            "vector_sha256": vector_sha256(&vector),
            "embedding_nanos": elapsed,
            "latency_note": "search latency samples exclude query embedding time",
        }),
        vector,
        usage,
        exclude: None,
    })
}

/// Read the vector of the single row whose stable ID is `record_id`.
pub async fn row_vector(
    adapter: &LanceAdapter,
    table: &str,
    version: u64,
    id_column: &str,
    vector_field: &str,
    record_id: &RecordId,
    cancellation: &CancellationToken,
) -> std::result::Result<Vec<f64>, String> {
    let id_type = adapter
        .schema(table, Some(version), cancellation)
        .await
        .ok()
        .and_then(|schema| {
            schema
                .arrow_schema
                .field_with_name(id_column)
                .ok()
                .map(|field| field.data_type().clone())
        });
    let sql = format!(
        "SELECT {} FROM {} WHERE {} LIMIT 2",
        crate::lance_util::sql_quote_ident(vector_field),
        crate::lance_util::sql_quote_ident(SOURCE_ALIAS),
        crate::lance_util::sql_id_eq_predicate(id_column, record_id.as_str(), id_type.as_ref()),
    );
    let table = SqlTable {
        table: table.to_owned(),
        alias: Some(SOURCE_ALIAS.into()),
        version: Some(version),
    };
    let result = adapter
        .execute_sql(SqlRequest::new(sql, vec![table]), cancellation.clone())
        .await
        .map_err(|error| crate::lance_util::redact_adapter_path(adapter, error))?;
    let mut stream = result.stream;
    let mut found: Option<Vec<f64>> = None;
    while let Some(batch) = stream.next().await {
        let batch =
            batch.map_err(|error| crate::lance_util::redact_adapter_path(adapter, error))?;
        let column = batch
            .column(0)
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .ok_or_else(|| format!("`{vector_field}` is not a fixed-size vector column"))?;
        let floats = column
            .values()
            .as_any()
            .downcast_ref::<Float32Array>()
            .ok_or_else(|| format!("`{vector_field}` does not hold Float32 components"))?;
        let width = usize::try_from(column.value_length()).unwrap_or(0);
        for row in 0..batch.num_rows() {
            if found.is_some() {
                return Err(format!(
                    "stable ID `{record_id}` matches more than one row at version {version}"
                ));
            }
            if column.is_null(row) {
                return Err(format!("row `{record_id}` has a null vector"));
            }
            let start = usize::try_from(column.value_offset(row))
                .map_err(|_| format!("row `{record_id}` has invalid vector offset"))?;
            let mut vector = Vec::with_capacity(width);
            for index in 0..width {
                let pos = start + index;
                if floats.is_null(pos) || !floats.value(pos).is_finite() {
                    return Err(format!(
                        "row `{record_id}` has a null or non-finite vector component at index {index}"
                    ));
                }
                vector.push(f64::from(floats.value(pos)));
            }
            found = Some(vector);
        }
    }
    found.ok_or_else(|| format!("no row has stable ID `{record_id}` at version {version}"))
}

fn vector_sha256(vector: &[f64]) -> String {
    let mut hash = Sha256::new();
    for value in vector {
        hash.update((*value as f32).to_bits().to_le_bytes());
    }
    crate::lance_util::encode_hex_lower(&hash.finalize())
}

fn invalid(message: impl Into<String>) -> RetrievalError {
    RetrievalError::InvalidDomain(message.into())
}

/// Offline, deterministic embedding provider for fixtures and demos: it
/// returns the vector declared for each exact text and refuses anything else.
/// It performs no inference and makes no network calls.
pub struct FixtureEmbeddingProvider {
    provider_id: String,
    dimensions: usize,
    vectors: BTreeMap<String, Vec<f32>>,
}

impl FixtureEmbeddingProvider {
    pub const PROVIDER_ID: &'static str = "sqlly-fixture-embeddings";

    pub fn new(dimensions: usize, vectors: BTreeMap<String, Vec<f32>>) -> Self {
        Self {
            provider_id: Self::PROVIDER_ID.into(),
            dimensions,
            vectors,
        }
    }
}

#[async_trait]
impl EmbeddingProvider for FixtureEmbeddingProvider {
    async fn embed(&self, text: &str) -> std::result::Result<Vec<f32>, EmbeddingError> {
        self.vectors.get(text).cloned().ok_or_else(|| {
            EmbeddingError::Other(format!(
                "the fixture provider declares no vector for this text ({} bytes)",
                text.len()
            ))
        })
    }

    fn dims(&self) -> usize {
        self.dimensions
    }

    fn provider_id(&self) -> &str {
        &self.provider_id
    }
}
