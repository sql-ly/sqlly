//! [`OpenAiEmbeddingProvider`]: an [`EmbeddingProvider`] backed by any
//! OpenAI-compatible `/v1/embeddings` HTTP endpoint (OpenAI, Azure OpenAI,
//! Voyage, Cohere, vLLM, LiteLLM, LM Studio, OpenRouter, etc.).

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::catalog::{EmbeddingError, EmbeddingProvider};
use crate::outbound::{Client, Feature, SendError, send_to_model};

/// Default OpenAI embeddings API base URL.
pub const DEFAULT_OPENAI_EMBED_BASE_URL: &str = "https://api.openai.com/v1";

/// Default Voyage AI embeddings API base URL.
pub const DEFAULT_VOYAGE_EMBED_BASE_URL: &str = "https://api.voyageai.com/v1";

/// Default local vLLM OpenAI-compatible base URL.
pub const DEFAULT_VLLM_EMBED_BASE_URL: &str = "http://127.0.0.1:8000/v1";

/// Default Azure OpenAI REST API version for embeddings deployments.
pub const DEFAULT_AZURE_OPENAI_API_VERSION: &str = "2024-06-01";

/// Probe text used to discover embedding dimensionality at connect time.
const DIMS_PROBE_TEXT: &str = "sqlly";

/// Maximum number of inputs sent in a single `/embeddings` request.
const EMBED_BATCH_SIZE: usize = 64;

/// Maximum number of cached single-text query embeddings kept in memory.
const QUERY_CACHE_CAP: usize = 256;

/// Configuration for an OpenAI-compatible `/v1/embeddings` provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiEmbedConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub timeout: Duration,
    pub probe_timeout: Duration,
    /// Optional Matryoshka output dimensionality (`dimensions` request field).
    pub dimensions: Option<usize>,
    /// When true, send the API key via Azure OpenAI's `api-key` header instead
    /// of `Authorization: Bearer`.
    pub use_azure_api_key_header: bool,
}

impl Default for OpenAiEmbedConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_OPENAI_EMBED_BASE_URL.to_owned(),
            api_key: None,
            timeout: Duration::from_secs(60),
            probe_timeout: Duration::from_secs(15),
            dimensions: None,
            use_azure_api_key_header: false,
        }
    }
}

impl OpenAiEmbedConfig {
    /// Load configuration from environment variables:
    /// - `SQLLY_OPENAI_EMBED_BASE_URL` or `OPENAI_BASE_URL` (default `https://api.openai.com/v1`)
    /// - `SQLLY_OPENAI_EMBED_API_KEY` or `OPENAI_API_KEY` (optional for local servers)
    /// - `SQLLY_OPENAI_EMBED_TIMEOUT_SECS` (optional, default 60)
    pub fn from_env() -> Self {
        let base_url = std::env::var("SQLLY_OPENAI_EMBED_BASE_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("OPENAI_BASE_URL")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            })
            .unwrap_or_else(|| DEFAULT_OPENAI_EMBED_BASE_URL.to_owned());
        let api_key = std::env::var("SQLLY_OPENAI_EMBED_API_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("OPENAI_API_KEY")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
        let timeout = std::env::var("SQLLY_OPENAI_EMBED_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&secs| secs > 0)
            .map(Duration::from_secs)
            .unwrap_or(Duration::from_secs(60));
        Self {
            base_url,
            api_key,
            timeout,
            probe_timeout: Duration::from_secs(15).min(timeout),
            dimensions: None,
            use_azure_api_key_header: false,
        }
    }

    /// Preset for OpenAI's hosted `/v1/embeddings` API.
    pub fn openai() -> Self {
        Self::default()
    }

    /// Preset for an Azure OpenAI embeddings deployment.
    ///
    /// Accepts either a resource base URL (`https://<resource>.openai.azure.com`)
    /// or a full deployment URL.
    pub fn azure_openai(
        endpoint: impl AsRef<str>,
        deployment: impl AsRef<str>,
        api_version: Option<&str>,
    ) -> Self {
        let version = api_version
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or(DEFAULT_AZURE_OPENAI_API_VERSION);
        let endpoint = endpoint.as_ref().trim().trim_end_matches('/');
        let deployment = deployment.as_ref().trim().trim_matches('/');
        let base_url = if endpoint.contains("/openai/deployments/") {
            if endpoint.contains('?') {
                endpoint.to_owned()
            } else if endpoint.ends_with("/embeddings") {
                format!("{endpoint}?api-version={version}")
            } else {
                format!("{endpoint}/embeddings?api-version={version}")
            }
        } else if deployment.is_empty() {
            endpoint.to_owned()
        } else {
            format!("{endpoint}/openai/deployments/{deployment}/embeddings?api-version={version}")
        };
        Self::default()
            .with_base_url(base_url)
            .with_azure_api_key_header(true)
    }

    /// Preset for Voyage AI's OpenAI-compatible `/v1/embeddings` API.
    pub fn voyage() -> Self {
        Self::default().with_base_url(DEFAULT_VOYAGE_EMBED_BASE_URL)
    }

    /// Preset for a local vLLM OpenAI-compatible server.
    pub fn vllm() -> Self {
        Self::default().with_base_url(DEFAULT_VLLM_EMBED_BASE_URL)
    }

    /// Preset for a local Ollama server's OpenAI-compatible `/v1/embeddings` route.
    pub fn ollama_compat() -> Self {
        Self::default().with_base_url(format!("{}/v1", crate::ollama::DEFAULT_BASE_URL))
    }

    /// Preset for a local MLX sidecar server's OpenAI-compatible `/v1/embeddings` route.
    pub fn mlx_compat() -> Self {
        Self::default().with_base_url(format!("{}/v1", crate::mlx::DEFAULT_BASE_URL))
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        let key = api_key.into();
        self.api_key = (!key.trim().is_empty()).then_some(key);
        self
    }

    pub fn with_dimensions(mut self, dimensions: Option<usize>) -> Self {
        self.dimensions = dimensions.filter(|&d| d > 0);
        self
    }

    pub fn with_azure_api_key_header(mut self, enabled: bool) -> Self {
        self.use_azure_api_key_header = enabled;
        self
    }

    /// Full URL for the embeddings endpoint (`{base_url}/embeddings`),
    /// preserving any query string (such as Azure OpenAI's `?api-version=…`).
    pub fn embeddings_url(&self) -> String {
        let trimmed = self.base_url.trim();
        if let Some((path, query)) = trimmed.split_once('?') {
            let path = path.trim_end_matches('/');
            if path.ends_with("/embeddings") {
                format!("{path}?{query}")
            } else {
                format!("{path}/embeddings?{query}")
            }
        } else {
            let path = trimmed.trim_end_matches('/');
            if path.ends_with("/embeddings") {
                path.to_owned()
            } else {
                format!("{path}/embeddings")
            }
        }
    }
}

#[derive(Debug, Error)]
pub enum OpenAiEmbedError {
    #[error("HTTP client error: {0}")]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Send(#[from] SendError),
    #[error("embedding endpoint returned HTTP {status}: {body}")]
    Status { status: u16, body: String },
    #[error("embedding response was invalid: {0}")]
    InvalidResponse(String),
}

#[derive(Debug, Serialize)]
struct EmbedRequest<'a> {
    model: &'a str,
    input: &'a [&'a str],
    #[serde(skip_serializing_if = "Option::is_none")]
    dimensions: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct EmbedResponse {
    data: Vec<EmbedDatum>,
}

#[derive(Debug, Deserialize)]
struct EmbedDatum {
    index: usize,
    embedding: Vec<f32>,
}

/// An [`EmbeddingProvider`] that calls an OpenAI-compatible `/embeddings`
/// endpoint with bounded batching and a small in-memory cache for single-text
/// interactive queries.
#[derive(Debug)]
pub struct OpenAiEmbeddingProvider {
    client: Client,
    url: String,
    api_key: Option<String>,
    use_azure_api_key_header: bool,
    model: String,
    dimensions_param: Option<usize>,
    dims: usize,
    provider_id: String,
    query_cache: Mutex<HashMap<String, Vec<f32>>>,
}

fn build_client(timeout: Duration) -> Result<Client, OpenAiEmbedError> {
    Ok(Client::new(Feature::AiEmbeddings, move |builder| {
        builder.timeout(timeout)
    })?)
}

impl OpenAiEmbeddingProvider {
    /// Connect to the endpoint and probe output dimensionality with one small
    /// input. When `config.dimensions` is set, the probe verifies the endpoint
    /// honors it.
    pub async fn connect(
        config: &OpenAiEmbedConfig,
        model: impl Into<String>,
    ) -> Result<Self, OpenAiEmbedError> {
        let model = model.into();
        let url = config.embeddings_url();
        let probe_client = build_client(config.probe_timeout)?;
        let probe = post_embeddings(
            &probe_client,
            &url,
            config.api_key.as_deref(),
            config.use_azure_api_key_header,
            &model,
            &[DIMS_PROBE_TEXT],
            config.dimensions,
        )
        .await?;
        let dims = probe
            .first()
            .map(Vec::len)
            .filter(|&len| len > 0)
            .ok_or_else(|| {
                OpenAiEmbedError::InvalidResponse(format!(
                    "embedding model '{model}' returned an empty vector"
                ))
            })?;
        let client = build_client(config.timeout)?;
        Ok(Self::from_parts(
            client,
            url,
            config.api_key.clone(),
            config.use_azure_api_key_header,
            model,
            config.dimensions,
            dims,
        ))
    }

    /// Construct without a startup probe when the caller already knows the
    /// exact output dimensionality (for example, from a Lance vector column).
    pub fn with_known_dims(
        config: &OpenAiEmbedConfig,
        model: impl Into<String>,
        dims: usize,
    ) -> Result<Self, OpenAiEmbedError> {
        if dims == 0 {
            return Err(OpenAiEmbedError::InvalidResponse(
                "embedding dimensionality must be at least 1".into(),
            ));
        }
        let client = build_client(config.timeout)?;
        Ok(Self::from_parts(
            client,
            config.embeddings_url(),
            config.api_key.clone(),
            config.use_azure_api_key_header,
            model.into(),
            config.dimensions,
            dims,
        ))
    }

    fn from_parts(
        client: Client,
        url: String,
        api_key: Option<String>,
        use_azure_api_key_header: bool,
        model: String,
        dimensions_param: Option<usize>,
        dims: usize,
    ) -> Self {
        let provider_id = format!("openai:{model}");
        Self {
            client,
            url,
            api_key,
            use_azure_api_key_header,
            model,
            dimensions_param,
            dims,
            provider_id,
            query_cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    fn cache_get(&self, text: &str) -> Option<Vec<f32>> {
        self.query_cache.lock().get(text).cloned()
    }

    fn cache_put(&self, text: &str, vector: Vec<f32>) {
        let mut cache = self.query_cache.lock();
        if cache.len() >= QUERY_CACHE_CAP {
            cache.clear();
        }
        cache.insert(text.to_owned(), vector);
    }
}

async fn post_embeddings(
    client: &Client,
    url: &str,
    api_key: Option<&str>,
    use_azure_api_key_header: bool,
    model: &str,
    inputs: &[&str],
    dimensions: Option<usize>,
) -> Result<Vec<Vec<f32>>, OpenAiEmbedError> {
    if inputs.is_empty() {
        return Ok(Vec::new());
    }
    let body = EmbedRequest {
        model,
        input: inputs,
        dimensions,
    };
    let mut request = client.post(url).json(&body);
    if let Some(key) = api_key.filter(|k| !k.trim().is_empty()) {
        if use_azure_api_key_header {
            request = request.header("api-key", key.trim());
        } else {
            request = request.bearer_auth(key.trim());
        }
    }
    let response = send_to_model(Feature::AiEmbeddings, model, request).await?;
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        let trimmed: String = text.chars().take(512).collect();
        return Err(OpenAiEmbedError::Status {
            status: status.as_u16(),
            body: trimmed,
        });
    }
    let mut parsed: EmbedResponse = response.json().await?;
    if parsed.data.len() != inputs.len() {
        return Err(OpenAiEmbedError::InvalidResponse(format!(
            "endpoint returned {} embeddings for {} inputs",
            parsed.data.len(),
            inputs.len()
        )));
    }
    parsed.data.sort_by_key(|datum| datum.index);
    let mut out = Vec::with_capacity(parsed.data.len());
    for (expected_index, datum) in parsed.data.into_iter().enumerate() {
        if datum.index != expected_index {
            return Err(OpenAiEmbedError::InvalidResponse(format!(
                "missing embedding for input index {expected_index}"
            )));
        }
        if datum.embedding.is_empty() {
            return Err(OpenAiEmbedError::InvalidResponse(format!(
                "empty embedding returned at index {expected_index}"
            )));
        }
        if datum.embedding.iter().any(|value| !value.is_finite()) {
            return Err(OpenAiEmbedError::InvalidResponse(format!(
                "non-finite value in embedding at index {expected_index}"
            )));
        }
        out.push(datum.embedding);
    }
    Ok(out)
}

#[async_trait]
impl EmbeddingProvider for OpenAiEmbeddingProvider {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
        if let Some(cached) = self.cache_get(text) {
            return Ok(cached);
        }
        let vectors = post_embeddings(
            &self.client,
            &self.url,
            self.api_key.as_deref(),
            self.use_azure_api_key_header,
            &self.model,
            &[text],
            self.dimensions_param,
        )
        .await
        .map_err(|err| EmbeddingError::Other(err.to_string()))?;
        let vector = vectors
            .into_iter()
            .next()
            .ok_or_else(|| EmbeddingError::Other("missing embedding in response".into()))?;
        self.cache_put(text, vector.clone());
        Ok(vector)
    }

    async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        let mut out = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(EMBED_BATCH_SIZE) {
            let refs: Vec<&str> = chunk.iter().map(String::as_str).collect();
            let vectors = post_embeddings(
                &self.client,
                &self.url,
                self.api_key.as_deref(),
                self.use_azure_api_key_header,
                &self.model,
                &refs,
                self.dimensions_param,
            )
            .await
            .map_err(|err| EmbeddingError::Other(err.to_string()))?;
            out.extend(vectors);
        }
        Ok(out)
    }

    async fn embed_batch_model(
        &self,
        input: &[String],
        model: Option<&str>,
    ) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        let target = model.unwrap_or(&self.model);
        if target != self.model {
            return Err(EmbeddingError::Other(format!(
                "OpenAiEmbeddingProvider was constructed for model '{}' but asked to embed with '{}'",
                self.model, target
            )));
        }
        self.embed_batch(input).await
    }

    fn dims(&self) -> usize {
        self.dims
    }

    fn dims_for(&self, model: Option<&str>) -> Option<usize> {
        match model {
            None => Some(self.dims),
            Some(m) if m == self.model => Some(self.dims),
            Some(_) => None,
        }
    }

    fn provider_id(&self) -> &str {
        &self.provider_id
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    async fn start_mock_server(
        hits: Arc<AtomicUsize>,
        expected_auth: Option<String>,
        out_of_order: bool,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let hits = hits.clone();
                let expected_auth = expected_auth.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    hits.fetch_add(1, Ordering::SeqCst);

                    if let Some(auth) = expected_auth {
                        let expected_header = format!("authorization: Bearer {auth}");
                        let has_auth = raw
                            .lines()
                            .any(|line| line.eq_ignore_ascii_case(&expected_header));
                        if !has_auth {
                            let resp = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 12\r\n\r\nunauthorized";
                            let _ = socket.write_all(resp.as_bytes()).await;
                            return;
                        }
                    }

                    let body_str = raw.split("\r\n\r\n").nth(1).unwrap_or("{}");
                    let req: serde_json::Value =
                        serde_json::from_str(body_str).unwrap_or_else(|_| serde_json::json!({}));
                    let inputs = req["input"].as_array().map(|arr| arr.len()).unwrap_or(1);
                    let dims = req["dimensions"].as_u64().unwrap_or(3) as usize;
                    let mut data: Vec<serde_json::Value> = (0..inputs)
                        .map(|idx| {
                            let mut vec = vec![0.0f32; dims];
                            vec[0] = (idx + 1) as f32;
                            serde_json::json!({
                                "object": "embedding",
                                "index": idx,
                                "embedding": vec
                            })
                        })
                        .collect();
                    if out_of_order && data.len() > 1 {
                        data.reverse();
                    }
                    let json = serde_json::json!({ "object": "list", "data": data }).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        json.len(),
                        json
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}/v1")
    }

    #[tokio::test]
    async fn openai_provider_embeds_sorts_out_of_order_and_caches_single_queries() {
        let hits = Arc::new(AtomicUsize::new(0));
        let base_url = start_mock_server(hits.clone(), Some("secret-key".into()), true).await;
        let config = OpenAiEmbedConfig::default()
            .with_base_url(base_url)
            .with_api_key("secret-key")
            .with_dimensions(Some(4));

        let provider = OpenAiEmbeddingProvider::connect(&config, "text-embedding-3-small")
            .await
            .expect("connect");
        assert_eq!(provider.dims(), 4);
        assert_eq!(provider.provider_id(), "openai:text-embedding-3-small");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Single embed caches repeated identical queries.
        let v1 = provider.embed("hello world").await.expect("first embed");
        let v2 = provider.embed("hello world").await.expect("cached embed");
        assert_eq!(v1, v2);
        assert_eq!(v1.len(), 4);
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        // Batch embed sorts out-of-order responses by index.
        let batch = provider
            .embed_batch(&["first".into(), "second".into()])
            .await
            .expect("batch");
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0][0], 1.0);
        assert_eq!(batch[1][0], 2.0);
    }

    #[tokio::test]
    async fn openai_provider_surfaces_http_errors() {
        let hits = Arc::new(AtomicUsize::new(0));
        let base_url = start_mock_server(hits, Some("right-key".into()), false).await;
        let config = OpenAiEmbedConfig::default()
            .with_base_url(base_url)
            .with_api_key("wrong-key");
        let err = OpenAiEmbeddingProvider::connect(&config, "text-embedding-3-small")
            .await
            .unwrap_err();
        assert!(matches!(err, OpenAiEmbedError::Status { status: 401, .. }));
    }

    #[test]
    fn embeddings_url_preserves_query_string_and_presets_set_defaults() {
        let azure = OpenAiEmbedConfig::azure_openai(
            "https://my-resource.openai.azure.com/",
            "embed-deploy",
            Some("2024-06-01"),
        );
        assert!(azure.use_azure_api_key_header);
        assert_eq!(
            azure.embeddings_url(),
            "https://my-resource.openai.azure.com/openai/deployments/embed-deploy/embeddings?api-version=2024-06-01"
        );

        assert_eq!(
            OpenAiEmbedConfig::openai().embeddings_url(),
            "https://api.openai.com/v1/embeddings"
        );
        assert_eq!(
            OpenAiEmbedConfig::voyage().embeddings_url(),
            "https://api.voyageai.com/v1/embeddings"
        );
        assert_eq!(
            OpenAiEmbedConfig::vllm().embeddings_url(),
            "http://127.0.0.1:8000/v1/embeddings"
        );
        assert_eq!(
            OpenAiEmbedConfig::ollama_compat().embeddings_url(),
            "http://127.0.0.1:11434/v1/embeddings"
        );
        assert_eq!(
            OpenAiEmbedConfig::mlx_compat().embeddings_url(),
            "http://127.0.0.1:18123/v1/embeddings"
        );
    }
}
