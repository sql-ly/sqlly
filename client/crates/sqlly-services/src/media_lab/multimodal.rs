//! Text-to-image and image-to-vector search through an explicitly configured
//! multimodal encoder.
//!
//! SQLLY never picks a model for the user and never embeds over the network
//! without opt-in. A search is refused unless the encoder declares the same
//! embedding space and dimensions as the corpus vectors and accepts the query
//! modality: equal dimensions alone never imply compatibility.

use std::collections::{BTreeMap, BTreeSet};

use arrow_array::{Array, Float32Array};
use async_trait::async_trait;
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlly_lance::{
    CancellationToken, DataType, DistanceMetric, LanceAdapter, LanceError, SearchMode,
    SearchRequest,
};
use sqlly_retrieval::{CorpusEmbeddingRef, Modality, ModelRef};

use super::{MediaLabError, extract_scalar_text};

pub const MAX_MULTIMODAL_K: usize = 200;
pub const MAX_QUERY_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_QUERY_TEXT_CHARS: usize = 4_096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputModality {
    Text,
    Image,
}

/// Where inference runs. A service on another machine counts as network
/// inference and needs the user's opt-in; a loopback service on this machine
/// does not, matching the query embedders in Search Lab and Detective.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLocality {
    InProcess,
    LocalService,
    RemoteService,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultimodalModelDeclaration {
    pub model: ModelRef,
    pub accepts: BTreeSet<InputModality>,
    pub locality: ModelLocality,
}

#[derive(Debug, thiserror::Error)]
pub enum EncoderError {
    #[error("the encoder does not accept {0:?} input")]
    UnsupportedModality(InputModality),
    #[error("encoder failed: {0}")]
    Failed(String),
}

#[async_trait]
pub trait MultimodalEncoder: Send + Sync {
    fn declaration(&self) -> &MultimodalModelDeclaration;
    async fn encode_text(&self, text: &str) -> Result<Vec<f32>, EncoderError>;
    async fn encode_image(&self, bytes: &[u8]) -> Result<Vec<f32>, EncoderError>;
}

/// Offline, deterministic encoder for tests and demos. Registered inputs map
/// to fixed vectors; anything else gets a SHA-256-seeded unit vector, which is
/// stable but carries no meaning, and the declaration says so through its
/// provider name.
pub struct DeterministicFixtureEncoder {
    declaration: MultimodalModelDeclaration,
    texts: BTreeMap<String, Vec<f32>>,
    images: BTreeMap<String, Vec<f32>>,
}

impl DeterministicFixtureEncoder {
    pub fn new(model: ModelRef) -> Self {
        Self {
            declaration: MultimodalModelDeclaration {
                model,
                accepts: [InputModality::Text, InputModality::Image]
                    .into_iter()
                    .collect(),
                locality: ModelLocality::InProcess,
            },
            texts: BTreeMap::new(),
            images: BTreeMap::new(),
        }
    }

    pub fn with_text(mut self, text: impl Into<String>, vector: Vec<f32>) -> Self {
        self.texts.insert(text.into(), vector);
        self
    }

    /// Registers the vector returned for images with these exact bytes.
    pub fn with_image(mut self, bytes: &[u8], vector: Vec<f32>) -> Self {
        self.images.insert(sha256_hex(bytes), vector);
        self
    }

    fn hashed_vector(&self, bytes: &[u8]) -> Vec<f32> {
        let dims = self.declaration.model.dimensions;
        let mut out = Vec::with_capacity(dims);
        let mut counter = 0u32;
        while out.len() < dims {
            let mut hasher = Sha256::new();
            hasher.update(bytes);
            hasher.update(counter.to_le_bytes());
            let digest = hasher.finalize();
            let (words, _) = digest.as_chunks::<4>();
            for word in words {
                if out.len() == dims {
                    break;
                }
                let raw = u32::from_le_bytes(*word);
                out.push((raw as f32 / u32::MAX as f32) * 2.0 - 1.0);
            }
            counter += 1;
        }
        let norm = out
            .iter()
            .map(|v| v * v)
            .sum::<f32>()
            .sqrt()
            .max(f32::EPSILON);
        out.iter().map(|v| v / norm).collect()
    }
}

#[async_trait]
impl MultimodalEncoder for DeterministicFixtureEncoder {
    fn declaration(&self) -> &MultimodalModelDeclaration {
        &self.declaration
    }

    async fn encode_text(&self, text: &str) -> Result<Vec<f32>, EncoderError> {
        Ok(self
            .texts
            .get(text)
            .cloned()
            .unwrap_or_else(|| self.hashed_vector(text.as_bytes())))
    }

    async fn encode_image(&self, bytes: &[u8]) -> Result<Vec<f32>, EncoderError> {
        Ok(self
            .images
            .get(&sha256_hex(bytes))
            .cloned()
            .unwrap_or_else(|| self.hashed_vector(bytes)))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum MultimodalQuery {
    Text(String),
    Image(#[serde(skip)] Vec<u8>),
}

impl MultimodalQuery {
    pub fn modality(&self) -> InputModality {
        match self {
            Self::Text(_) => InputModality::Text,
            Self::Image(_) => InputModality::Image,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MultimodalSearchRequest {
    pub table: String,
    pub version: Option<u64>,
    pub vector_column: String,
    pub id_column: String,
    /// The user's declaration of the model that produced the corpus vectors.
    pub corpus: CorpusEmbeddingRef,
    pub query: MultimodalQuery,
    pub k: usize,
    pub metric: DistanceMetric,
    pub filter: Option<String>,
    /// Required for any encoder that is not in-process.
    pub network_inference_opt_in: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MultimodalHit {
    pub rank: usize,
    pub id: String,
    pub distance: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MultimodalSearchReport {
    pub table: String,
    pub resolved_version: u64,
    pub query_modality: InputModality,
    pub model_id: String,
    pub embedding_space: String,
    pub metric: DistanceMetric,
    pub exact_search: bool,
    pub hits: Vec<MultimodalHit>,
    /// English sentences; [`MultimodalCaveat::from_english`] recovers the
    /// kind of each so a UI can word it in its own language.
    pub caveats: Vec<String>,
}

/// The fixed caveats a multimodal search report can carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultimodalCaveat {
    SimilarityNotIdentity,
    FixtureEncoder,
}

impl MultimodalCaveat {
    pub const ALL: [Self; 2] = [Self::SimilarityNotIdentity, Self::FixtureEncoder];

    pub fn english(self) -> &'static str {
        match self {
            Self::SimilarityNotIdentity => {
                "Scores compare the query with stored vectors in the declared embedding space; they are similarity, not identity or label truth."
            }
            Self::FixtureEncoder => {
                "The fixture encoder is deterministic test data, not a trained model."
            }
        }
    }

    pub fn from_english(caveat: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.english() == caveat)
    }
}

/// Every reason a search would be refused, checked before any encoding.
pub fn check_multimodal_compatibility(
    declaration: &MultimodalModelDeclaration,
    corpus: &CorpusEmbeddingRef,
    query: InputModality,
    column_dimensions: usize,
    network_inference_opt_in: bool,
) -> Result<(), MediaLabError> {
    let refuse = |msg: String| Err(MediaLabError::InvalidInput(msg));
    declaration
        .model
        .validate()
        .map_err(|err| MediaLabError::InvalidInput(err.to_string()))?;
    corpus
        .validate()
        .map_err(|err| MediaLabError::InvalidInput(err.to_string()))?;
    if declaration.locality == ModelLocality::RemoteService && !network_inference_opt_in {
        return refuse(
            "this encoder runs on another machine; allow sending the query to it before searching"
                .to_owned(),
        );
    }
    if !declaration.accepts.contains(&query) {
        return refuse(format!(
            "the selected model does not accept {query:?} queries"
        ));
    }
    if declaration.model.embedding_space != corpus.embedding_space {
        return refuse(format!(
            "the model's embedding space `{}` is not declared compatible with the corpus space `{}`; equal dimensions do not make vectors comparable",
            declaration.model.embedding_space.as_str(),
            corpus.embedding_space.as_str()
        ));
    }
    if declaration.model.dimensions != corpus.dimensions || corpus.dimensions != column_dimensions {
        return refuse(format!(
            "dimension mismatch: model {}, declared corpus {}, column {column_dimensions}",
            declaration.model.dimensions, corpus.dimensions
        ));
    }
    let cross_modal = query == InputModality::Text && corpus.model.modality == Modality::Image
        || query == InputModality::Image && corpus.model.modality == Modality::Text;
    if cross_modal && declaration.model.modality != Modality::Multimodal {
        return refuse(
            "cross-modal search needs a model declared multimodal over a shared text–image space"
                .to_owned(),
        );
    }
    Ok(())
}

pub async fn search_media_with_model(
    adapter: &LanceAdapter,
    encoder: &dyn MultimodalEncoder,
    request: &MultimodalSearchRequest,
    cancellation: &CancellationToken,
) -> Result<MultimodalSearchReport, MediaLabError> {
    if request.k == 0 || request.k > MAX_MULTIMODAL_K {
        return Err(MediaLabError::InvalidInput(format!(
            "K must be in 1..={MAX_MULTIMODAL_K}"
        )));
    }
    match &request.query {
        MultimodalQuery::Text(text)
            if text.trim().is_empty() || text.chars().count() > MAX_QUERY_TEXT_CHARS =>
        {
            return Err(MediaLabError::InvalidInput(format!(
                "query text must be 1..={MAX_QUERY_TEXT_CHARS} characters"
            )));
        }
        MultimodalQuery::Image(bytes)
            if bytes.is_empty() || bytes.len() > MAX_QUERY_IMAGE_BYTES =>
        {
            return Err(MediaLabError::InvalidInput(format!(
                "query image must be 1..={MAX_QUERY_IMAGE_BYTES} bytes"
            )));
        }
        _ => {}
    }
    let schema = adapter
        .schema(&request.table, request.version, cancellation)
        .await?;
    let field = schema
        .arrow_schema
        .field_with_name(&request.vector_column)
        .map_err(|_| {
            MediaLabError::Lance(LanceError::UnknownColumn {
                table: request.table.clone(),
                column: request.vector_column.clone(),
            })
        })?;
    let DataType::FixedSizeList(_, dims) = field.data_type() else {
        return Err(MediaLabError::InvalidInput(
            "the corpus vector column must be a fixed-size list".to_owned(),
        ));
    };
    let declaration = encoder.declaration();
    check_multimodal_compatibility(
        declaration,
        &request.corpus,
        request.query.modality(),
        usize::try_from(*dims).unwrap_or(0),
        request.network_inference_opt_in,
    )?;

    let vector = match &request.query {
        MultimodalQuery::Text(text) => encoder.encode_text(text).await,
        MultimodalQuery::Image(bytes) => {
            if let Err(err) =
                sqlly_lance::media::inspect_bytes_with_limit(bytes, MAX_QUERY_IMAGE_BYTES)
            {
                return Err(MediaLabError::InvalidInput(format!(
                    "query image is not a supported image: {err}"
                )));
            }
            encoder.encode_image(bytes).await
        }
    }
    .map_err(|err| MediaLabError::InvalidInput(err.to_string()))?;
    if vector.len() != declaration.model.dimensions || vector.iter().any(|v| !v.is_finite()) {
        return Err(MediaLabError::InvalidInput(format!(
            "the encoder returned {} values (expected {} finite values)",
            vector.len(),
            declaration.model.dimensions
        )));
    }
    if cancellation.is_cancelled() {
        return Err(LanceError::Cancelled.into());
    }

    let mut search = SearchRequest::new(&request.table, &request.vector_column, vector);
    search.version = Some(schema.resolved_version);
    search.k = request.k;
    search.mode = SearchMode::Exact;
    search.metric = request.metric;
    search.filter = request.filter.clone();
    search.projection = vec![request.id_column.clone()];
    let result = adapter.search(search, cancellation.clone()).await?;
    let mut stream = result.stream;
    let mut hits = Vec::new();
    while let Some(batch) = stream.try_next().await? {
        let distances = batch
            .column_by_name("_distance")
            .and_then(|c| c.as_any().downcast_ref::<Float32Array>());
        for row in 0..batch.num_rows() {
            let Some(id) = extract_scalar_text(&batch, &request.id_column, row) else {
                continue;
            };
            let Some(distance) = distances
                .filter(|d| !d.is_null(row))
                .map(|d| d.value(row))
                .filter(|v| v.is_finite())
            else {
                continue;
            };
            hits.push(MultimodalHit {
                rank: hits.len() + 1,
                id,
                distance,
            });
        }
    }

    let mut caveats = vec![MultimodalCaveat::SimilarityNotIdentity.english().to_owned()];
    if declaration.model.provider.contains("fixture") {
        caveats.push(MultimodalCaveat::FixtureEncoder.english().to_owned());
    }
    Ok(MultimodalSearchReport {
        table: request.table.clone(),
        resolved_version: schema.resolved_version,
        query_modality: request.query.modality(),
        model_id: declaration.model.id.as_str().to_owned(),
        embedding_space: declaration.model.embedding_space.as_str().to_owned(),
        metric: request.metric,
        exact_search: true,
        hits,
        caveats,
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    super::hex_sha256(bytes)
}
