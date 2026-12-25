//! Embedding step: provider resolution, cost/budget gates, batching,
//! bounded concurrency and retries with backoff. Providers are the existing
//! `sqlly_ai` [`EmbeddingProvider`] implementations plus an offline fixture.
//! Cost is never guessed: it comes from the user's configuration, and a
//! nonzero estimate needs explicit approval before the first call.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::{StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlly_ai::catalog::{DynEmbeddingProvider, EmbeddingError, EmbeddingProvider};
use sqlly_lance::CancellationToken;

use super::IngestionError;
use super::config::{EmbeddingConfig, ProviderKind};
use super::lineage::{ModelLineage, sha256_hex};

pub const FIXTURE_PROVIDER_ID: &str = "sqlly-fixture-token-hash-v1";

/// Deterministic, L2-normalized offline vectors built from signed token-hash buckets.
/// Texts that share words land near each other, which is enough to exercise
/// retrieval end to end. Artificial, never a semantic-quality benchmark.
pub struct FixtureEmbeddingProvider {
    dimensions: usize,
}

impl FixtureEmbeddingProvider {
    pub fn new(dimensions: usize) -> Self {
        Self { dimensions }
    }
}

pub fn fixture_vector(text: &str, dimensions: usize) -> Vec<f32> {
    if dimensions == 0 {
        return Vec::new();
    }
    let mut vector = vec![0.0f32; dimensions];
    for token in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
    {
        let lowered = token.to_lowercase();
        let digest = Sha256::digest(lowered.as_bytes());
        let bucket = (u64::from_le_bytes(digest[0..8].try_into().expect("8 bytes"))
            % dimensions as u64) as usize;
        vector[bucket] += if digest[8] & 1 == 0 { 1.0 } else { -1.0 };
    }
    let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 0.0 {
        vector.iter_mut().for_each(|v| *v /= norm);
    } else if let Some(first) = vector.first_mut() {
        // Text without tokens still gets a valid, non-zero vector.
        *first = 1.0;
    }
    vector
}

#[async_trait]
impl EmbeddingProvider for FixtureEmbeddingProvider {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
        Ok(fixture_vector(text, self.dimensions))
    }

    fn dims(&self) -> usize {
        self.dimensions
    }

    fn provider_id(&self) -> &str {
        FIXTURE_PROVIDER_ID
    }
}

/// Provider plus the identity recorded on every chunk it embeds.
#[derive(Clone)]
pub struct ResolvedEmbedder {
    pub provider: DynEmbeddingProvider,
    pub lineage: ModelLineage,
    /// Model name passed to the provider (`None` for providers bound to one).
    pub model_arg: Option<String>,
}

impl ResolvedEmbedder {
    pub fn fixture(config: &EmbeddingConfig) -> Self {
        Self {
            provider: Arc::new(FixtureEmbeddingProvider::new(config.dimensions)),
            lineage: lineage_for(config),
            model_arg: None,
        }
    }

    /// Wrap any provider (tests, hosts with their own provider wiring).
    pub fn custom(provider: DynEmbeddingProvider, config: &EmbeddingConfig) -> Self {
        Self {
            provider,
            lineage: lineage_for(config),
            model_arg: Some(config.model.clone()),
        }
    }
}

pub fn lineage_for(config: &EmbeddingConfig) -> ModelLineage {
    ModelLineage {
        provider: match config.provider {
            ProviderKind::Fixture => "fixture".into(),
            ProviderKind::Ollama => "ollama".into(),
            ProviderKind::Mlx => "mlx".into(),
            ProviderKind::OpenAi => "openai".into(),
        },
        model_id: config.model.clone(),
        revision: config.revision.clone(),
        dimensions: config.dimensions,
    }
}

/// Build the configured provider. Ollama and MLX are local runtimes; a base
/// URL that is not loopback counts as network inference and needs approval.
pub async fn resolve_embedder(
    config: &EmbeddingConfig,
    approve_network: bool,
) -> Result<ResolvedEmbedder, IngestionError> {
    let provider: DynEmbeddingProvider = match config.provider {
        ProviderKind::Fixture => return Ok(ResolvedEmbedder::fixture(config)),
        ProviderKind::Ollama => {
            let ollama = sqlly_ai::ollama::OllamaConfig::from_env();
            require_local_or_approved(&ollama.base_url, approve_network)?;
            Arc::new(
                sqlly_ai::ollama::OllamaEmbeddingProvider::connect(&ollama, config.model.clone())
                    .await
                    .map_err(|error| IngestionError::Provider(format!("Ollama: {error}")))?,
            )
        }
        ProviderKind::Mlx => {
            let mlx = sqlly_ai::mlx::MlxSidecarConfig::from_env();
            require_local_or_approved(&mlx.base_url, approve_network)?;
            Arc::new(
                sqlly_ai::mlx::MlxSidecarEmbeddingProvider::connect(&mlx, config.model.clone())
                    .await
                    .map_err(|error| IngestionError::Provider(format!("MLX: {error}")))?,
            )
        }
        ProviderKind::OpenAi => {
            let openai = sqlly_ai::openai_embed::OpenAiEmbedConfig::from_env();
            require_local_or_approved(&openai.base_url, approve_network)?;
            Arc::new(
                sqlly_ai::openai_embed::OpenAiEmbeddingProvider::connect(
                    &openai,
                    config.model.clone(),
                )
                .await
                .map_err(|error| IngestionError::Provider(format!("OpenAI-compatible: {error}")))?,
            )
        }
    };
    if provider.dims() != config.dimensions {
        return Err(IngestionError::Provider(format!(
            "model {} reports {} dimensions but the pipeline expects {}",
            config.model,
            provider.dims(),
            config.dimensions
        )));
    }
    Ok(ResolvedEmbedder {
        provider,
        lineage: lineage_for(config),
        model_arg: Some(config.model.clone()),
    })
}

fn require_local_or_approved(base_url: &str, approved: bool) -> Result<(), IngestionError> {
    let host = url::Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default();
    let local = matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]");
    if local || approved {
        Ok(())
    } else {
        Err(IngestionError::ApprovalRequired(format!(
            "embedding endpoint {host} is not on this machine; pass the network approval to send text there"
        )))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CostEstimate {
    pub token_estimate: u64,
    /// Zero when the configuration declares the calls free.
    pub estimated_cost: f64,
    pub currency: String,
    pub basis: String,
}

pub const COST_BASIS: &str = "Estimated from configured tokenizer counts and the price per million tokens in the pipeline configuration; the provider's bill may differ.";

pub fn estimate_cost(config: &EmbeddingConfig, token_estimate: u64) -> CostEstimate {
    CostEstimate {
        token_estimate,
        estimated_cost: token_estimate as f64 * config.cost.per_million_tokens / 1_000_000.0,
        currency: config.cost.currency.clone(),
        basis: COST_BASIS.to_owned(),
    }
}

/// Gate before the first provider call: paid calls need approval, and the
/// hard budget (cost and tokens) must cover the whole planned run.
pub fn check_budget(
    config: &EmbeddingConfig,
    estimate: &CostEstimate,
    approve_paid_calls: bool,
) -> Result<(), IngestionError> {
    if estimate.estimated_cost > 0.0 && !approve_paid_calls {
        return Err(IngestionError::ApprovalRequired(format!(
            "embedding {} estimated tokens would cost about {:.4} {}; rerun with paid-call approval",
            estimate.token_estimate, estimate.estimated_cost, estimate.currency
        )));
    }
    if let Some(max) = config.budget.max_estimated_cost
        && estimate.estimated_cost > max
    {
        return Err(IngestionError::BudgetExceeded(format!(
            "estimated cost {:.4} {} exceeds the budget of {max:.4}",
            estimate.estimated_cost, estimate.currency
        )));
    }
    if let Some(max) = config.budget.max_tokens
        && estimate.token_estimate > max
    {
        return Err(IngestionError::BudgetExceeded(format!(
            "estimated {} tokens exceed the budget of {max}",
            estimate.token_estimate
        )));
    }
    Ok(())
}

/// Counters the run report shows.
#[derive(Debug, Default)]
pub struct EmbedStats {
    pub calls: AtomicU64,
    pub retries: AtomicU64,
    pub texts: AtomicU64,
}

/// Embed `texts` in order, `batch_size` per call, at most `concurrency`
/// calls in flight, each retried with exponential backoff.
pub async fn embed_texts(
    embedder: &ResolvedEmbedder,
    config: &EmbeddingConfig,
    texts: Vec<String>,
    stats: &EmbedStats,
    cancel: &CancellationToken,
) -> Result<Vec<Vec<f32>>, IngestionError> {
    if config.batch_size == 0 {
        return Err(IngestionError::InvalidConfig(
            "embedding.batch_size must be at least 1".into(),
        ));
    }
    let mut batches = Vec::with_capacity(texts.len().div_ceil(config.batch_size));
    let mut iter = texts.into_iter();
    loop {
        let batch: Vec<String> = iter.by_ref().take(config.batch_size).collect();
        if batch.is_empty() {
            break;
        }
        batches.push(batch);
    }
    let concurrency = config.concurrency.max(1);
    let results: Vec<Vec<Vec<f32>>> = futures::stream::iter(batches)
        .map(|batch| embed_with_retry(embedder, config, batch, stats, cancel))
        .buffered(concurrency)
        .try_collect()
        .await?;
    let vectors: Vec<Vec<f32>> = results.into_iter().flatten().collect();
    for vector in &vectors {
        if vector.len() != config.dimensions {
            return Err(IngestionError::Validation(format!(
                "provider returned {} dimensions, expected {}",
                vector.len(),
                config.dimensions
            )));
        }
        if vector.iter().any(|value| !value.is_finite()) {
            return Err(IngestionError::Validation(
                "provider returned a non-finite vector value".into(),
            ));
        }
    }
    Ok(vectors)
}

async fn embed_with_retry(
    embedder: &ResolvedEmbedder,
    config: &EmbeddingConfig,
    batch: Vec<String>,
    stats: &EmbedStats,
    cancel: &CancellationToken,
) -> Result<Vec<Vec<f32>>, IngestionError> {
    let mut attempt = 0u32;
    loop {
        if cancel.is_cancelled() {
            return Err(IngestionError::Cancelled);
        }
        attempt += 1;
        stats.calls.fetch_add(1, Ordering::Relaxed);
        let result = embedder
            .provider
            .embed_batch_model(&batch, embedder.model_arg.as_deref())
            .await;
        match result {
            Ok(vectors) if vectors.len() == batch.len() => {
                stats.texts.fetch_add(batch.len() as u64, Ordering::Relaxed);
                return Ok(vectors);
            }
            Ok(vectors) => {
                return Err(IngestionError::Provider(format!(
                    "provider returned {} vectors for {} texts",
                    vectors.len(),
                    batch.len()
                )));
            }
            Err(error @ EmbeddingError::DimensionMismatch { .. }) => {
                return Err(IngestionError::Provider(error.to_string()));
            }
            Err(error) if attempt >= config.retry.max_attempts => {
                return Err(IngestionError::Provider(format!(
                    "{error} (after {attempt} attempts)"
                )));
            }
            Err(_) => {
                stats.retries.fetch_add(1, Ordering::Relaxed);
                let backoff = config
                    .retry
                    .initial_backoff_ms
                    .saturating_mul(1u64 << (attempt - 1).min(16))
                    .min(config.retry.max_backoff_ms);
                tokio::select! {
                    _ = cancel.cancelled() => return Err(IngestionError::Cancelled),
                    _ = tokio::time::sleep(Duration::from_millis(backoff)) => {}
                }
            }
        }
    }
}

/// Stable digest of a vector, for idempotency checks in tests and reports.
pub fn vector_fingerprint(vector: &[f32]) -> String {
    let bytes: Vec<u8> = vector.iter().flat_map(|v| v.to_le_bytes()).collect();
    sha256_hex(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingestion::config::{BudgetConfig, CostConfig, RetryConfig};
    use std::sync::atomic::AtomicUsize;

    fn config() -> EmbeddingConfig {
        EmbeddingConfig {
            provider: ProviderKind::Fixture,
            model: "fixture".into(),
            revision: "1".into(),
            dimensions: 16,
            batch_size: 2,
            concurrency: 2,
            max_input_tokens: None,
            retry: RetryConfig {
                max_attempts: 3,
                initial_backoff_ms: 1,
                max_backoff_ms: 2,
            },
            cost: CostConfig::default(),
            budget: BudgetConfig::default(),
        }
    }

    struct Flaky {
        failures_left: AtomicUsize,
    }

    #[async_trait]
    impl EmbeddingProvider for Flaky {
        async fn embed(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
            if self
                .failures_left
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(EmbeddingError::Other("transient".into()));
            }
            Ok(fixture_vector(text, 16))
        }
        fn dims(&self) -> usize {
            16
        }
        fn provider_id(&self) -> &str {
            "flaky"
        }
    }

    #[tokio::test]
    async fn retries_transient_failures_and_keeps_order() {
        let config = config();
        let embedder = ResolvedEmbedder::custom(
            Arc::new(Flaky {
                failures_left: AtomicUsize::new(2),
            }),
            &config,
        );
        let stats = EmbedStats::default();
        let texts: Vec<String> = (0..5).map(|i| format!("text {i}")).collect();
        let vectors = embed_texts(
            &embedder,
            &config,
            texts.clone(),
            &stats,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(vectors.len(), 5);
        for (text, vector) in texts.iter().zip(&vectors) {
            assert_eq!(vector, &fixture_vector(text, 16));
        }
        assert_eq!(stats.retries.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn paid_calls_need_approval_and_budget_is_hard() {
        let mut config = config();
        config.cost.per_million_tokens = 0.02;
        let estimate = estimate_cost(&config, 1_000_000);
        assert!((estimate.estimated_cost - 0.02).abs() < 1e-12);
        assert!(matches!(
            check_budget(&config, &estimate, false),
            Err(IngestionError::ApprovalRequired(_))
        ));
        assert!(check_budget(&config, &estimate, true).is_ok());
        config.budget.max_estimated_cost = Some(0.01);
        assert!(matches!(
            check_budget(&config, &estimate, true),
            Err(IngestionError::BudgetExceeded(_))
        ));
        let mut free = super::tests::config();
        free.budget.max_tokens = Some(10);
        assert!(check_budget(&free, &estimate_cost(&free, 11), false).is_err());
        assert!(check_budget(&free, &estimate_cost(&free, 10), false).is_ok());
    }

    #[test]
    fn fixture_vectors_are_deterministic_unit_vectors() {
        let a = fixture_vector("Printer jams on tray 2", 32);
        assert_eq!(a, fixture_vector("printer JAMS on tray 2", 32));
        let norm: f32 = a.iter().map(|v| v * v).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5);
        assert_eq!(fixture_vector("", 4), vec![1.0, 0.0, 0.0, 0.0]);
        assert_eq!(vector_fingerprint(&a), vector_fingerprint(&a.clone()));
    }

    #[test]
    fn remote_endpoints_need_network_approval() {
        assert!(require_local_or_approved("http://127.0.0.1:11434", false).is_ok());
        assert!(require_local_or_approved("http://gpu-box:11434", false).is_err());
        assert!(require_local_or_approved("http://gpu-box:11434", true).is_ok());
    }

    #[tokio::test]
    async fn guards_zero_dimensions_and_zero_batch_size() {
        assert!(fixture_vector("hello", 0).is_empty());
        let mut bad = config();
        bad.batch_size = 0;
        let embedder = ResolvedEmbedder::fixture(&bad);
        let stats = EmbedStats::default();
        assert!(
            embed_texts(
                &embedder,
                &bad,
                vec!["a".into()],
                &stats,
                &CancellationToken::new(),
            )
            .await
            .is_err()
        );
    }
}
