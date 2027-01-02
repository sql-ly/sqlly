//! Optional cross-encoder reranking client for hybrid and vector search results.
//!
//! Supports hosted providers (Cohere v2, Jina v1) and local or self-hosted
//! cross-encoder endpoints (TEI, vLLM, FastEmbed, Ollama-style `/rerank` and
//! `/v1/rerank` services).

use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::outbound::{Client, Feature, SendError, send_to_model};

/// Default Cohere v2 rerank endpoint.
pub const DEFAULT_COHERE_RERANK_URL: &str = "https://api.cohere.com/v2/rerank";
/// Default Cohere rerank model.
pub const DEFAULT_COHERE_RERANK_MODEL: &str = "rerank-v3.5";

/// Default Jina v1 rerank endpoint.
pub const DEFAULT_JINA_RERANK_URL: &str = "https://api.jina.ai/v1/rerank";
/// Default Jina rerank model.
pub const DEFAULT_JINA_RERANK_MODEL: &str = "jina-reranker-v2-base-multilingual";

/// Default local BGE / TEI rerank endpoint.
pub const DEFAULT_BGE_LOCAL_RERANK_URL: &str = "http://127.0.0.1:8080/rerank";
/// Default local BGE rerank model.
pub const DEFAULT_BGE_LOCAL_RERANK_MODEL: &str = "BAAI/bge-reranker-v2-m3";

/// Default request timeout in seconds.
pub const DEFAULT_RERANK_TIMEOUT_SECS: u64 = 30;

fn default_timeout_secs() -> u64 {
    DEFAULT_RERANK_TIMEOUT_SECS
}

/// Supported cross-encoder reranker providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RerankerProvider {
    Cohere,
    Jina,
    BgeLocal,
    CrossEncoderCompatible,
}

impl RerankerProvider {
    pub fn default_endpoint(self) -> &'static str {
        match self {
            Self::Cohere => DEFAULT_COHERE_RERANK_URL,
            Self::Jina => DEFAULT_JINA_RERANK_URL,
            Self::BgeLocal | Self::CrossEncoderCompatible => DEFAULT_BGE_LOCAL_RERANK_URL,
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::Cohere => DEFAULT_COHERE_RERANK_MODEL,
            Self::Jina => DEFAULT_JINA_RERANK_MODEL,
            Self::BgeLocal | Self::CrossEncoderCompatible => DEFAULT_BGE_LOCAL_RERANK_MODEL,
        }
    }

    pub fn requires_api_key(self) -> bool {
        matches!(self, Self::Cohere | Self::Jina)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cohere => "cohere",
            Self::Jina => "jina",
            Self::BgeLocal => "bge_local",
            Self::CrossEncoderCompatible => "cross_encoder_compatible",
        }
    }
}

/// Configuration for calling a cross-encoder reranker endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerankConfig {
    pub provider: RerankerProvider,
    /// Endpoint URL; when empty, falls back to [`RerankerProvider::default_endpoint`].
    #[serde(default)]
    pub endpoint: String,
    /// Model identifier; when empty, falls back to [`RerankerProvider::default_model`].
    #[serde(default)]
    pub model: String,
    /// Optional Bearer API key (required for Cohere and Jina, optional for local servers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// HTTP timeout in seconds (defaults to 30).
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

impl RerankConfig {
    pub fn cohere(api_key: impl Into<String>) -> Self {
        Self {
            provider: RerankerProvider::Cohere,
            endpoint: DEFAULT_COHERE_RERANK_URL.to_owned(),
            model: DEFAULT_COHERE_RERANK_MODEL.to_owned(),
            api_key: Some(api_key.into()),
            timeout_secs: DEFAULT_RERANK_TIMEOUT_SECS,
        }
    }

    pub fn jina(api_key: impl Into<String>) -> Self {
        Self {
            provider: RerankerProvider::Jina,
            endpoint: DEFAULT_JINA_RERANK_URL.to_owned(),
            model: DEFAULT_JINA_RERANK_MODEL.to_owned(),
            api_key: Some(api_key.into()),
            timeout_secs: DEFAULT_RERANK_TIMEOUT_SECS,
        }
    }

    pub fn bge_local(endpoint: impl Into<String>) -> Self {
        Self {
            provider: RerankerProvider::BgeLocal,
            endpoint: endpoint.into(),
            model: DEFAULT_BGE_LOCAL_RERANK_MODEL.to_owned(),
            api_key: None,
            timeout_secs: DEFAULT_RERANK_TIMEOUT_SECS,
        }
    }

    pub fn cross_encoder(endpoint: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: RerankerProvider::CrossEncoderCompatible,
            endpoint: endpoint.into(),
            model: model.into(),
            api_key: None,
            timeout_secs: DEFAULT_RERANK_TIMEOUT_SECS,
        }
    }

    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        let key = api_key.into();
        self.api_key = (!key.trim().is_empty()).then_some(key);
        self
    }

    pub fn with_timeout_secs(mut self, timeout_secs: u64) -> Self {
        self.timeout_secs = timeout_secs.max(1);
        self
    }

    pub fn effective_endpoint(&self) -> &str {
        let trimmed = self.endpoint.trim();
        if trimmed.is_empty() {
            self.provider.default_endpoint()
        } else {
            trimmed
        }
    }

    pub fn effective_model(&self) -> &str {
        let trimmed = self.model.trim();
        if trimmed.is_empty() {
            self.provider.default_model()
        } else {
            trimmed
        }
    }

    pub fn validate(&self) -> Result<(), RerankError> {
        let endpoint = self.effective_endpoint();
        if !endpoint.starts_with("http://") && !endpoint.starts_with("https://") {
            return Err(RerankError::InvalidConfig(format!(
                "reranker endpoint must start with http:// or https://, got `{endpoint}`"
            )));
        }
        if self.effective_model().is_empty() {
            return Err(RerankError::InvalidConfig(
                "reranker model must not be empty".into(),
            ));
        }
        if self.provider.requires_api_key()
            && self
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .is_none()
        {
            return Err(RerankError::InvalidConfig(format!(
                "{} reranker requires an API key",
                self.provider.as_str()
            )));
        }
        Ok(())
    }
}

/// Candidate document passed to a cross-encoder reranker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerankDocument {
    pub id: String,
    pub text: String,
}

/// Ranked result item returned by a cross-encoder reranker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RerankHit {
    pub index: usize,
    pub score: f64,
}

/// Errors produced by reranker configuration, HTTP transport, or response parsing.
#[derive(Debug, Error)]
pub enum RerankError {
    #[error("invalid reranker configuration: {0}")]
    InvalidConfig(String),
    #[error("reranker HTTP client error: {0}")]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Send(#[from] SendError),
    #[error("reranker endpoint returned HTTP {status}: {body}")]
    Status { status: u16, body: String },
    #[error("reranker response was invalid: {0}")]
    InvalidResponse(String),
}

/// Build the JSON request body for the configured reranker provider.
pub fn build_rerank_request_body(
    config: &RerankConfig,
    query: &str,
    documents: &[RerankDocument],
    top_n: Option<usize>,
) -> serde_json::Value {
    let texts: Vec<&str> = documents.iter().map(|doc| doc.text.as_str()).collect();
    let model = config.effective_model();
    let mut body = serde_json::json!({
        "model": model,
        "query": query,
        "documents": texts,
    });
    if let Some(n) = top_n {
        body["top_n"] = serde_json::json!(n);
    }
    body
}

#[derive(Debug, Deserialize)]
struct RawRerankItem {
    index: usize,
    #[serde(alias = "score")]
    relevance_score: f64,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawRerankResponse {
    /// Cohere v2, Jina v1, vLLM, Infinity: `{"results": [{"index": 0, "relevance_score": 0.9}]}`
    Results { results: Vec<RawRerankItem> },
    /// OpenAI-style proxy: `{"data": [{"index": 0, "score": 0.9}]}`
    Data { data: Vec<RawRerankItem> },
    /// HuggingFace TEI `/rerank`: `[{"index": 0, "score": 0.9}]`
    BareArray(Vec<RawRerankItem>),
}

/// Parse a Cohere v2, Jina v1, TEI/BGE, or cross-encoder-compatible JSON response.
///
/// Validates indices against `doc_count` and rejects non-finite scores, then
/// sorts descending by `score` (ties broken by ascending `index`).
pub fn parse_rerank_response(body: &str, doc_count: usize) -> Result<Vec<RerankHit>, RerankError> {
    let parsed: RawRerankResponse = serde_json::from_str(body).map_err(|err| {
        RerankError::InvalidResponse(format!("failed to parse rerank JSON payload: {err}"))
    })?;
    let items = match parsed {
        RawRerankResponse::Results { results } => results,
        RawRerankResponse::Data { data } => data,
        RawRerankResponse::BareArray(items) => items,
    };
    let mut hits = Vec::with_capacity(items.len());
    for item in items {
        if item.index >= doc_count {
            return Err(RerankError::InvalidResponse(format!(
                "reranker returned out-of-bounds document index {} for {} documents",
                item.index, doc_count
            )));
        }
        if !item.relevance_score.is_finite() {
            return Err(RerankError::InvalidResponse(format!(
                "reranker returned non-finite score for document index {}",
                item.index
            )));
        }
        hits.push(RerankHit {
            index: item.index,
            score: item.relevance_score,
        });
    }
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.index.cmp(&b.index))
    });
    Ok(hits)
}

fn build_client(timeout_secs: u64) -> Result<Client, RerankError> {
    let timeout = Duration::from_secs(timeout_secs.max(1));
    Ok(Client::new(Feature::AiEmbeddings, move |builder| {
        builder.timeout(timeout)
    })?)
}

/// Rerank `documents` against `query` using the configured cross-encoder provider.
pub async fn rerank_documents(
    config: &RerankConfig,
    query: &str,
    documents: &[RerankDocument],
    top_n: Option<usize>,
) -> Result<Vec<RerankHit>, RerankError> {
    config.validate()?;
    if query.trim().is_empty() {
        return Err(RerankError::InvalidConfig(
            "rerank query must not be empty".into(),
        ));
    }
    if top_n == Some(0) {
        return Err(RerankError::InvalidConfig(
            "rerank top_n must be greater than zero".into(),
        ));
    }
    if documents.is_empty() {
        return Ok(Vec::new());
    }

    let client = build_client(config.timeout_secs)?;
    let endpoint = config.effective_endpoint();
    let body = build_rerank_request_body(config, query, documents, top_n);

    let mut request = client.post(endpoint).json(&body);
    if let Some(key) = config
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        request = request.bearer_auth(key);
    }

    let model = config.effective_model();
    let response = send_to_model(Feature::AiEmbeddings, model, request).await?;
    let status = response.status();
    let response_text = response.text().await?;
    if !status.is_success() {
        let trimmed: String = response_text.chars().take(512).collect();
        return Err(RerankError::Status {
            status: status.as_u16(),
            body: trimmed,
        });
    }

    let mut hits = parse_rerank_response(&response_text, documents.len())?;
    if let Some(limit) = top_n {
        hits.truncate(limit);
    }
    Ok(hits)
}

/// Reorder search `items` according to `hits`, invoking `attach_score` on each
/// retained item with its cross-encoder score.
///
/// Out-of-bounds or duplicate hit indices are safely ignored.
pub fn apply_rerank_order<T>(
    items: Vec<T>,
    hits: &[RerankHit],
    mut attach_score: impl FnMut(&mut T, f64),
) -> Vec<T> {
    let mut slots: Vec<Option<T>> = items.into_iter().map(Some).collect();
    let mut ordered = Vec::with_capacity(hits.len().min(slots.len()));
    for hit in hits {
        if let Some(slot) = slots.get_mut(hit.index)
            && let Some(mut item) = slot.take()
        {
            attach_score(&mut item, hit.score);
            ordered.push(item);
        }
    }
    ordered
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn sample_docs() -> Vec<RerankDocument> {
        vec![
            RerankDocument {
                id: "doc-0".into(),
                text: "PostgreSQL vacuum tuning".into(),
            },
            RerankDocument {
                id: "doc-1".into(),
                text: "LanceDB hybrid search and reranking".into(),
            },
            RerankDocument {
                id: "doc-2".into(),
                text: "Arrow columnar memory layout".into(),
            },
        ]
    }

    #[test]
    fn request_payload_serialization_for_all_providers() {
        let docs = sample_docs();

        let cohere = RerankConfig::cohere("cohere-secret");
        assert_eq!(cohere.effective_endpoint(), DEFAULT_COHERE_RERANK_URL);
        assert_eq!(cohere.effective_model(), DEFAULT_COHERE_RERANK_MODEL);
        let payload = build_rerank_request_body(&cohere, "hybrid search", &docs, Some(2));
        assert_eq!(payload["model"], "rerank-v3.5");
        assert_eq!(payload["query"], "hybrid search");
        assert_eq!(payload["top_n"], 2);
        assert_eq!(payload["documents"].as_array().unwrap().len(), 3);
        assert_eq!(
            payload["documents"][1],
            "LanceDB hybrid search and reranking"
        );

        let jina = RerankConfig::jina("jina-secret");
        assert_eq!(jina.effective_endpoint(), DEFAULT_JINA_RERANK_URL);
        assert_eq!(jina.effective_model(), DEFAULT_JINA_RERANK_MODEL);
        let jina_payload = build_rerank_request_body(&jina, "hybrid search", &docs, None);
        assert_eq!(jina_payload["model"], "jina-reranker-v2-base-multilingual");
        assert!(jina_payload.get("top_n").is_none());

        let bge = RerankConfig::bge_local("http://127.0.0.1:8080/v1/rerank");
        assert_eq!(bge.effective_model(), "BAAI/bge-reranker-v2-m3");
        assert!(bge.validate().is_ok());

        let custom = RerankConfig::cross_encoder("http://localhost:9000/rerank", "ms-marco-minilm");
        let custom_payload = build_rerank_request_body(&custom, "hybrid", &docs, Some(1));
        assert_eq!(custom_payload["model"], "ms-marco-minilm");
        assert_eq!(custom_payload["top_n"], 1);
    }

    #[test]
    fn parse_cohere_v2_response() {
        let json = r#"{
            "id": "req-123",
            "results": [
                {"index": 2, "relevance_score": 0.41},
                {"index": 1, "relevance_score": 0.97},
                {"index": 0, "relevance_score": 0.12}
            ]
        }"#;
        let hits = parse_rerank_response(json, 3).unwrap();
        assert_eq!(
            hits,
            vec![
                RerankHit {
                    index: 1,
                    score: 0.97
                },
                RerankHit {
                    index: 2,
                    score: 0.41
                },
                RerankHit {
                    index: 0,
                    score: 0.12
                },
            ]
        );
    }

    #[test]
    fn parse_jina_v1_response() {
        let json = r#"{
            "model": "jina-reranker-v2-base-multilingual",
            "results": [
                {"index": 1, "relevance_score": 0.88, "document": {"text": "LanceDB"}},
                {"index": 0, "relevance_score": 0.88, "document": {"text": "Postgres"}}
            ]
        }"#;
        let hits = parse_rerank_response(json, 3).unwrap();
        // Equal scores tie-break by ascending index.
        assert_eq!(
            hits,
            vec![
                RerankHit {
                    index: 0,
                    score: 0.88
                },
                RerankHit {
                    index: 1,
                    score: 0.88
                },
            ]
        );
    }

    #[test]
    fn parse_tei_and_bge_bare_array_response() {
        let tei_json = r#"[
            {"index": 2, "score": 0.25},
            {"index": 1, "score": 0.93}
        ]"#;
        let hits = parse_rerank_response(tei_json, 3).unwrap();
        assert_eq!(
            hits,
            vec![
                RerankHit {
                    index: 1,
                    score: 0.93
                },
                RerankHit {
                    index: 2,
                    score: 0.25
                },
            ]
        );

        let data_json = r#"{"data": [{"index": 0, "score": 0.65}]}"#;
        let data_hits = parse_rerank_response(data_json, 3).unwrap();
        assert_eq!(
            data_hits,
            vec![RerankHit {
                index: 0,
                score: 0.65
            }]
        );
    }

    #[test]
    fn error_handling_for_config_and_invalid_responses() {
        // Cohere & Jina require API keys.
        let mut no_key = RerankConfig::cohere("");
        no_key.api_key = None;
        assert!(matches!(
            no_key.validate(),
            Err(RerankError::InvalidConfig(_))
        ));

        let bad_url = RerankConfig::bge_local("ftp://localhost/rerank");
        assert!(matches!(
            bad_url.validate(),
            Err(RerankError::InvalidConfig(_))
        ));

        // Out-of-bounds index.
        let oob = r#"{"results": [{"index": 5, "relevance_score": 0.9}]}"#;
        assert!(matches!(
            parse_rerank_response(oob, 3),
            Err(RerankError::InvalidResponse(_))
        ));

        // Malformed JSON.
        assert!(matches!(
            parse_rerank_response("{not json", 3),
            Err(RerankError::InvalidResponse(_))
        ));
    }

    #[test]
    fn apply_rerank_order_reorders_and_attaches_scores() {
        #[derive(Debug, PartialEq)]
        struct Hit {
            id: &'static str,
            rerank_score: Option<f64>,
        }

        let items = vec![
            Hit {
                id: "a",
                rerank_score: None,
            },
            Hit {
                id: "b",
                rerank_score: None,
            },
            Hit {
                id: "c",
                rerank_score: None,
            },
        ];
        let hits = vec![
            RerankHit {
                index: 2,
                score: 0.95,
            },
            RerankHit {
                index: 0,
                score: 0.60,
            },
            // Duplicate and out-of-bounds should be ignored safely.
            RerankHit {
                index: 2,
                score: 0.10,
            },
            RerankHit {
                index: 99,
                score: 0.99,
            },
        ];

        let reordered = apply_rerank_order(items, &hits, |item, score| {
            item.rerank_score = Some(score);
        });
        assert_eq!(
            reordered,
            vec![
                Hit {
                    id: "c",
                    rerank_score: Some(0.95)
                },
                Hit {
                    id: "a",
                    rerank_score: Some(0.60)
                },
            ]
        );
    }

    #[tokio::test]
    async fn rerank_documents_roundtrip_and_http_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for i in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0_u8; 4096];
                let _ = socket.read(&mut buf).await.unwrap();
                let response = if i == 0 {
                    let body = r#"{"results":[{"index":1,"relevance_score":0.99},{"index":0,"relevance_score":0.22}]}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    let body = r#"{"error":"unauthorized"}"#;
                    format!(
                        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                };
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let config =
            RerankConfig::bge_local(format!("http://{addr}/rerank")).with_api_key("test-token");
        let docs = sample_docs();

        let hits = rerank_documents(&config, "hybrid search", &docs, Some(1))
            .await
            .unwrap();
        assert_eq!(
            hits,
            vec![RerankHit {
                index: 1,
                score: 0.99
            }]
        );

        let err = rerank_documents(&config, "hybrid search", &docs, None)
            .await
            .unwrap_err();
        assert!(matches!(err, RerankError::Status { status: 401, .. }));

        // Empty docs short-circuit without hitting the network.
        let empty = rerank_documents(&config, "hybrid search", &[], None)
            .await
            .unwrap();
        assert!(empty.is_empty());

        server.await.unwrap();
    }
}
