//! A multimodal encoder served over HTTP by a local embedding server.
//!
//! The protocol is the OpenAI-compatible `POST {base}/embeddings` call with
//! the `modality` extension that Infinity (`michaelf34/infinity`) uses for
//! CLIP-style models: text goes in `input` as plain strings with
//! `"modality": "text"`, images go in `input` as `data:<mime>;base64,…` URIs
//! with `"modality": "image"`, and both come back as `data[].embedding` in
//! one shared vector space. The user names the URL, the model, the embedding
//! space and the dimensions; nothing here picks a vendor or a model.

use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use serde::{Deserialize, Serialize};
use sqlly_ai::outbound::{Client, Feature, SendError, send_to_model};
use sqlly_retrieval::{EmbeddingSpaceId, Modality, ModelId, ModelRef, VectorNormalization};

use super::multimodal::{
    EncoderError, InputModality, MAX_QUERY_IMAGE_BYTES, ModelLocality, MultimodalEncoder,
    MultimodalModelDeclaration,
};

/// The provider name recorded on the encoder's model declaration.
pub const HTTP_ENCODER_PROVIDER: &str = "openai-compatible-http";
/// The largest embedding a server may return.
pub const MAX_HTTP_ENCODER_DIMENSIONS: usize = 16_384;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ERROR_DETAIL_CHARS: usize = 300;

/// What the user configured for the media search encoder.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HttpEncoderSettings {
    /// Server base URL, e.g. `http://127.0.0.1:7997`. `/embeddings` is
    /// appended unless the URL already ends with it.
    pub base_url: String,
    /// Model name sent in each request, e.g. `openai/clip-vit-base-patch32`.
    pub model: String,
    /// The embedding space the corpus vectors must declare. Empty means the
    /// model name.
    pub embedding_space: String,
    /// Length of every vector the model returns.
    pub dimensions: usize,
}

/// Why the settings cannot build an encoder.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HttpEncoderConfigError {
    #[error("no encoder URL is set")]
    MissingUrl,
    #[error("the encoder URL is not a valid http(s) URL: {0}")]
    InvalidUrl(String),
    #[error("no encoder model is set")]
    MissingModel,
    #[error("the encoder dimensions must be between 1 and {MAX_HTTP_ENCODER_DIMENSIONS}")]
    InvalidDimensions,
}

impl HttpEncoderSettings {
    /// True when the user has started filling the settings in; an untouched
    /// configuration means "no encoder", not an error.
    pub fn is_blank(&self) -> bool {
        self.base_url.trim().is_empty()
            && self.model.trim().is_empty()
            && self.embedding_space.trim().is_empty()
            && self.dimensions == 0
    }

    pub fn embedding_space(&self) -> String {
        let space = self.embedding_space.trim();
        if space.is_empty() {
            self.model.trim().to_owned()
        } else {
            space.to_owned()
        }
    }

    /// The full embeddings URL, checked.
    pub fn endpoint(&self) -> Result<url::Url, HttpEncoderConfigError> {
        let base = self.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(HttpEncoderConfigError::MissingUrl);
        }
        let full = if base.ends_with("/embeddings") {
            base.to_owned()
        } else {
            format!("{base}/embeddings")
        };
        let url = url::Url::parse(&full)
            .map_err(|error| HttpEncoderConfigError::InvalidUrl(error.to_string()))?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(HttpEncoderConfigError::InvalidUrl(
                "embedded credentials are not allowed in the encoder URL".to_owned(),
            ));
        }
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(HttpEncoderConfigError::InvalidUrl(full));
        }
        Ok(url)
    }

    pub fn validate(&self) -> Result<url::Url, HttpEncoderConfigError> {
        let endpoint = self.endpoint()?;
        if self.model.trim().is_empty() {
            return Err(HttpEncoderConfigError::MissingModel);
        }
        if self.dimensions == 0 || self.dimensions > MAX_HTTP_ENCODER_DIMENSIONS {
            return Err(HttpEncoderConfigError::InvalidDimensions);
        }
        Ok(endpoint)
    }
}

/// Loopback hosts run on this machine; anything else is network inference.
fn locality_of(url: &url::Url) -> ModelLocality {
    let loopback = match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if loopback {
        ModelLocality::LocalService
    } else {
        ModelLocality::RemoteService
    }
}

pub struct HttpMultimodalEncoder {
    declaration: MultimodalModelDeclaration,
    endpoint: url::Url,
    model: String,
    client: Client,
}

impl HttpMultimodalEncoder {
    pub fn new(settings: &HttpEncoderSettings) -> Result<Self, HttpEncoderConfigError> {
        let endpoint = settings.validate()?;
        let model_name = settings.model.trim().to_owned();
        let mut model = ModelRef::new(
            ModelId::from(format!("{model_name}:{HTTP_ENCODER_PROVIDER}")),
            HTTP_ENCODER_PROVIDER,
            model_name.clone(),
            "server-default",
            Modality::Multimodal,
            settings.dimensions,
            VectorNormalization::Unknown,
            EmbeddingSpaceId::from(settings.embedding_space()),
        );
        model.endpoint_ref = Some(endpoint.to_string());
        let client = Client::new(Feature::AiEmbeddings, |builder| {
            builder
                .timeout(REQUEST_TIMEOUT)
                .connect_timeout(CONNECT_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
        })
        .map_err(|error| HttpEncoderConfigError::InvalidUrl(error.to_string()))?;
        Ok(Self {
            declaration: MultimodalModelDeclaration {
                model,
                accepts: [InputModality::Text, InputModality::Image]
                    .into_iter()
                    .collect(),
                locality: locality_of(&endpoint),
            },
            endpoint,
            model: model_name,
            client,
        })
    }

    pub fn endpoint(&self) -> &url::Url {
        &self.endpoint
    }

    async fn embed(&self, input: String, modality: &str) -> Result<Vec<f32>, EncoderError> {
        let body = EmbeddingRequest {
            model: &self.model,
            input: [input],
            encoding_format: "float",
            modality,
        };
        let request = self.client.post(&self.endpoint).json(&body);
        let response = send_to_model(Feature::AiEmbeddings, &self.model, request)
            .await
            .map_err(|error| {
                EncoderError::Failed(match error {
                    SendError::NotSent(why) => why.to_string(),
                    SendError::Redirected(redirected) => redirected.to_string(),
                    SendError::Http(error) => format!(
                        "could not reach the encoder at {}: {}",
                        self.endpoint,
                        without_url(error)
                    ),
                })
            })?;
        let status = response.status();
        let bytes =
            match crate::lance_util::read_response_bounded(response, MAX_RESPONSE_BYTES).await {
                Ok(bytes) => bytes,
                Err(crate::lance_util::BoundedReadError::TooLarge { .. }) => {
                    return Err(EncoderError::Failed(format!(
                        "the encoder response is larger than {MAX_RESPONSE_BYTES} bytes"
                    )));
                }
                Err(crate::lance_util::BoundedReadError::Transport(error)) => {
                    return Err(EncoderError::Failed(format!(
                        "the encoder response could not be read: {}",
                        without_url(error)
                    )));
                }
            };
        if !status.is_success() {
            return Err(EncoderError::Failed(format!(
                "the encoder returned HTTP {}: {}",
                status.as_u16(),
                error_detail(&bytes)
            )));
        }
        let parsed: EmbeddingResponse = serde_json::from_slice(&bytes).map_err(|error| {
            EncoderError::Failed(format!(
                "the encoder response is not an embeddings response: {error}"
            ))
        })?;
        let vector = parsed
            .data
            .into_iter()
            .min_by_key(|item| item.index.unwrap_or(0))
            .map(|item| item.embedding)
            .ok_or_else(|| EncoderError::Failed("the encoder returned no embedding".to_owned()))?;
        let expected = self.declaration.model.dimensions;
        if vector.len() != expected {
            return Err(EncoderError::Failed(format!(
                "the encoder returned {} dimensions but the setting says {expected}; check the model and the Dimensions setting",
                vector.len()
            )));
        }
        if vector.iter().any(|value| !value.is_finite()) {
            return Err(EncoderError::Failed(
                "the encoder returned a non-finite value".to_owned(),
            ));
        }
        Ok(vector)
    }
}

#[async_trait]
impl MultimodalEncoder for HttpMultimodalEncoder {
    fn declaration(&self) -> &MultimodalModelDeclaration {
        &self.declaration
    }

    async fn encode_text(&self, text: &str) -> Result<Vec<f32>, EncoderError> {
        self.embed(text.to_owned(), "text").await
    }

    async fn encode_image(&self, bytes: &[u8]) -> Result<Vec<f32>, EncoderError> {
        let mime = sqlly_lance::media::inspect_bytes_with_limit(bytes, MAX_QUERY_IMAGE_BYTES)
            .map(|descriptor| descriptor.kind.mime())
            .map_err(|_| EncoderError::UnsupportedModality(InputModality::Image))?;
        let encoded_len = bytes.len().div_ceil(3).saturating_mul(4);
        let mut uri =
            String::with_capacity("data:".len() + mime.len() + ";base64,".len() + encoded_len);
        uri.push_str("data:");
        uri.push_str(mime);
        uri.push_str(";base64,");
        base64::engine::general_purpose::STANDARD.encode_string(bytes, &mut uri);
        self.embed(uri, "image").await
    }
}

#[derive(Serialize)]
struct EmbeddingRequest<'a> {
    model: &'a str,
    input: [String; 1],
    encoding_format: &'a str,
    modality: &'a str,
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingItem>,
}

#[derive(Deserialize)]
struct EmbeddingItem {
    embedding: Vec<f32>,
    #[serde(default)]
    index: Option<usize>,
}

fn without_url(error: reqwest::Error) -> String {
    if error.is_timeout() {
        return "the request timed out".to_owned();
    }
    if error.is_connect() {
        return "the connection was refused or failed".to_owned();
    }
    error.without_url().to_string()
}

/// The server's own message from an OpenAI (`error.message`) or FastAPI
/// (`detail`) error body, else the start of the body.
fn error_detail(bytes: &[u8]) -> String {
    let parsed: Option<serde_json::Value> = serde_json::from_slice(bytes).ok();
    let message = parsed.as_ref().and_then(|value| {
        value
            .pointer("/error/message")
            .or_else(|| value.get("error"))
            .or_else(|| value.get("detail"))
            .or_else(|| value.get("message"))
            .map(|found| match found {
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            })
    });
    let text = message.unwrap_or_else(|| String::from_utf8_lossy(bytes).trim().to_owned());
    if text.is_empty() {
        return "no details".to_owned();
    }
    text.chars().take(MAX_ERROR_DETAIL_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    /// Serves one request with `status` and `body`, handing the request body
    /// back through the returned channel.
    async fn fake_server(status: &str, body: String) -> (String, oneshot::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let status = status.to_owned();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                let n = stream.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw).to_string();
                if let Some(split) = text.find("\r\n\r\n") {
                    let length = text[..split]
                        .lines()
                        .find_map(|line| {
                            let lower = line.to_ascii_lowercase();
                            lower
                                .strip_prefix("content-length:")
                                .map(|value| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if raw.len() >= split + 4 + length {
                        let request = String::from_utf8_lossy(&raw).to_string();
                        let _ = tx.send(request);
                        break;
                    }
                }
            }
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        (url, rx)
    }

    fn settings(url: &str, dimensions: usize) -> HttpEncoderSettings {
        HttpEncoderSettings {
            base_url: url.to_owned(),
            model: "openai/clip-vit-base-patch32".to_owned(),
            embedding_space: "clip-vit-b32".to_owned(),
            dimensions,
        }
    }

    fn request_json(raw: &str) -> serde_json::Value {
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("POST /embeddings "), "{head}");
        serde_json::from_str(body).unwrap()
    }

    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    #[tokio::test]
    async fn text_query_posts_text_modality_and_reads_the_vector() {
        let (url, request) = fake_server(
            "200 OK",
            r#"{"object":"list","data":[{"object":"embedding","embedding":[0.5,-0.25,0.125],"index":0}],"model":"m"}"#.to_owned(),
        )
        .await;
        let encoder = HttpMultimodalEncoder::new(&settings(&url, 3)).unwrap();
        assert_eq!(encoder.declaration().locality, ModelLocality::LocalService);
        assert_eq!(encoder.declaration().model.modality, Modality::Multimodal);
        assert_eq!(
            encoder.declaration().model.embedding_space.as_str(),
            "clip-vit-b32"
        );
        let vector = encoder.encode_text("red running shoe").await.unwrap();
        assert_eq!(vector, vec![0.5, -0.25, 0.125]);
        let json = request_json(&request.await.unwrap());
        assert_eq!(json["model"], "openai/clip-vit-base-patch32");
        assert_eq!(json["modality"], "text");
        assert_eq!(json["encoding_format"], "float");
        assert_eq!(json["input"], serde_json::json!(["red running shoe"]));
    }

    #[tokio::test]
    async fn image_query_posts_a_base64_data_uri() {
        let (url, request) = fake_server(
            "200 OK",
            r#"{"data":[{"embedding":[1.0,0.0,0.0],"index":0}]}"#.to_owned(),
        )
        .await;
        let encoder = HttpMultimodalEncoder::new(&settings(&format!("{url}/"), 3)).unwrap();
        let vector = encoder.encode_image(PNG_1X1).await.unwrap();
        assert_eq!(vector, vec![1.0, 0.0, 0.0]);
        let json = request_json(&request.await.unwrap());
        assert_eq!(json["modality"], "image");
        let input = json["input"][0].as_str().unwrap();
        let encoded = input.strip_prefix("data:image/png;base64,").unwrap();
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap(),
            PNG_1X1
        );
    }

    #[tokio::test]
    async fn a_vector_of_the_wrong_length_is_refused() {
        let (url, _request) = fake_server(
            "200 OK",
            r#"{"data":[{"embedding":[0.1,0.2],"index":0}]}"#.to_owned(),
        )
        .await;
        let encoder = HttpMultimodalEncoder::new(&settings(&url, 512)).unwrap();
        let error = encoder.encode_text("cat").await.unwrap_err().to_string();
        assert!(error.contains("returned 2 dimensions"), "{error}");
        assert!(error.contains("512"), "{error}");
    }

    #[tokio::test]
    async fn server_errors_carry_the_servers_message() {
        let (url, _request) = fake_server(
            "400 Bad Request",
            r#"{"error":{"message":"model does not support image input","type":"invalid_request_error"}}"#.to_owned(),
        )
        .await;
        let encoder = HttpMultimodalEncoder::new(&settings(&url, 3)).unwrap();
        let error = encoder.encode_image(PNG_1X1).await.unwrap_err().to_string();
        assert!(error.contains("HTTP 400"), "{error}");
        assert!(error.contains("does not support image input"), "{error}");

        let (url, _request) = fake_server(
            "422 Unprocessable Entity",
            r#"{"detail":"Model clip not found"}"#.to_owned(),
        )
        .await;
        let encoder = HttpMultimodalEncoder::new(&settings(&url, 3)).unwrap();
        let error = encoder.encode_text("cat").await.unwrap_err().to_string();
        assert!(error.contains("HTTP 422: Model clip not found"), "{error}");
    }

    #[tokio::test]
    async fn malformed_and_unreachable_servers_fail_plainly() {
        let (url, _request) = fake_server("200 OK", r#"{"nope":true}"#.to_owned()).await;
        let encoder = HttpMultimodalEncoder::new(&settings(&url, 3)).unwrap();
        let error = encoder.encode_text("cat").await.unwrap_err().to_string();
        assert!(error.contains("not an embeddings response"), "{error}");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let encoder =
            HttpMultimodalEncoder::new(&settings(&format!("http://127.0.0.1:{port}"), 3)).unwrap();
        let error = encoder.encode_text("cat").await.unwrap_err().to_string();
        assert!(error.contains("could not reach the encoder"), "{error}");
    }

    #[tokio::test]
    async fn non_image_bytes_are_refused_before_any_request() {
        let encoder = HttpMultimodalEncoder::new(&settings("http://127.0.0.1:9", 3)).unwrap();
        assert!(matches!(
            encoder.encode_image(b"not an image").await,
            Err(EncoderError::UnsupportedModality(InputModality::Image))
        ));
    }

    #[test]
    fn settings_are_validated_and_locality_follows_the_host() {
        assert!(HttpEncoderSettings::default().is_blank());
        assert_eq!(
            HttpEncoderSettings::default().validate().unwrap_err(),
            HttpEncoderConfigError::MissingUrl
        );
        let mut s = settings("ftp://example.com", 3);
        assert!(matches!(
            s.validate(),
            Err(HttpEncoderConfigError::InvalidUrl(_))
        ));
        s.base_url = "http://127.0.0.1:7997/v1/embeddings".into();
        assert_eq!(
            s.endpoint().unwrap().as_str(),
            "http://127.0.0.1:7997/v1/embeddings"
        );
        s.model = " ".into();
        assert_eq!(
            s.validate().unwrap_err(),
            HttpEncoderConfigError::MissingModel
        );
        s.model = "clip".into();
        s.dimensions = 0;
        assert_eq!(
            s.validate().unwrap_err(),
            HttpEncoderConfigError::InvalidDimensions
        );
        s.dimensions = 512;
        s.embedding_space = String::new();
        assert_eq!(s.embedding_space(), "clip");

        let remote = HttpMultimodalEncoder::new(&settings("https://embed.example.com", 3)).unwrap();
        assert_eq!(remote.declaration().locality, ModelLocality::RemoteService);
        let local = HttpMultimodalEncoder::new(&settings("http://localhost:7997", 3)).unwrap();
        assert_eq!(local.declaration().locality, ModelLocality::LocalService);
        let v6 = HttpMultimodalEncoder::new(&settings("http://[::1]:7997", 3)).unwrap();
        assert_eq!(v6.declaration().locality, ModelLocality::LocalService);
    }

    #[test]
    fn endpoint_rejects_embedded_credentials_without_echoing_them() {
        for raw in [
            "http://user:supersecret@127.0.0.1:7997",
            "https://user@embed.example.com",
            "http://:supersecret@127.0.0.1:7997/v1/embeddings",
            "ftp://user:supersecret@embed.example.com",
        ] {
            let err = settings(raw, 3).endpoint().unwrap_err();
            match err {
                HttpEncoderConfigError::InvalidUrl(message) => {
                    assert!(
                        !message.contains("supersecret"),
                        "error message leaked credential for {raw}: {message}"
                    );
                }
                other => panic!("expected InvalidUrl for {raw}, got {other:?}"),
            }
        }
    }
}
