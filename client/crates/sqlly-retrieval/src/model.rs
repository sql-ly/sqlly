use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::distance::VectorMetric;
use crate::error::{Result, RetrievalError};
use crate::evidence::ExecutionMode;
use crate::fingerprint::sha256_json;
use crate::id::{ConnectionId, DatasetId, EmbeddingSpaceId, ModelId, RecordId};

pub const DATASET_REF_SCHEMA_VERSION: u32 = 1;
pub const MODEL_REF_SCHEMA_VERSION: u32 = 1;
pub const SEARCH_INTENT_SCHEMA_VERSION: u32 = 1;
pub const RESOLVED_DATASET_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatasetSelector {
    Head,
    Version(u64),
    Tag(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatasetRef {
    pub schema_version: u32,
    pub id: DatasetId,
    pub connection_id: ConnectionId,
    pub namespace: Option<String>,
    pub table: String,
    pub branch: Option<String>,
    pub selector: DatasetSelector,
    pub schema_fingerprint: Option<String>,
    pub format_version: Option<String>,
}

impl DatasetRef {
    pub fn new(
        id: DatasetId,
        connection_id: ConnectionId,
        table: impl Into<String>,
        selector: DatasetSelector,
    ) -> Self {
        Self {
            schema_version: DATASET_REF_SCHEMA_VERSION,
            id,
            connection_id,
            namespace: None,
            table: table.into(),
            branch: None,
            selector,
            schema_fingerprint: None,
            format_version: None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != DATASET_REF_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "dataset reference",
                expected: DATASET_REF_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        self.id.validate("dataset ID")?;
        self.connection_id.validate("connection ID")?;
        if self.table.trim().is_empty() {
            return Err(RetrievalError::InvalidDomain(
                "dataset table must not be empty".into(),
            ));
        }
        if matches!(&self.selector, DatasetSelector::Tag(tag) if tag.trim().is_empty()) {
            return Err(RetrievalError::InvalidDomain(
                "dataset tag must not be empty".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn same_scope_ignoring_selector(&self, other: &Self) -> bool {
        self.schema_version == other.schema_version
            && self.id == other.id
            && self.connection_id == other.connection_id
            && self.namespace == other.namespace
            && self.table == other.table
            && self.branch == other.branch
            && self.schema_fingerprint == other.schema_fingerprint
            && self.format_version == other.format_version
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Text,
    Image,
    Audio,
    Multimodal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VectorNormalization {
    None,
    L2,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRef {
    pub schema_version: u32,
    pub id: ModelId,
    pub provider: String,
    pub provider_model_id: String,
    pub revision: String,
    pub modality: Modality,
    pub dimensions: usize,
    pub normalization: VectorNormalization,
    pub tokenizer: Option<String>,
    pub endpoint_ref: Option<String>,
    pub embedding_space: EmbeddingSpaceId,
}

impl ModelRef {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: ModelId,
        provider: impl Into<String>,
        provider_model_id: impl Into<String>,
        revision: impl Into<String>,
        modality: Modality,
        dimensions: usize,
        normalization: VectorNormalization,
        embedding_space: EmbeddingSpaceId,
    ) -> Self {
        Self {
            schema_version: MODEL_REF_SCHEMA_VERSION,
            id,
            provider: provider.into(),
            provider_model_id: provider_model_id.into(),
            revision: revision.into(),
            modality,
            dimensions,
            normalization,
            tokenizer: None,
            endpoint_ref: None,
            embedding_space,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != MODEL_REF_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "model reference",
                expected: MODEL_REF_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        self.id.validate("model ID")?;
        self.embedding_space.validate("embedding-space ID")?;
        for (field, value) in [
            ("model provider", &self.provider),
            ("provider model ID", &self.provider_model_id),
            ("model revision", &self.revision),
        ] {
            if value.trim().is_empty() {
                return Err(RetrievalError::InvalidDomain(format!(
                    "{field} must not be empty"
                )));
            }
        }
        if self.dimensions == 0 {
            return Err(RetrievalError::InvalidDomain(
                "model dimensions must be greater than zero".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorpusEmbeddingRef {
    pub model: ModelRef,
    pub embedding_space: EmbeddingSpaceId,
    pub corpus_fingerprint: String,
    pub dimensions: usize,
}

impl CorpusEmbeddingRef {
    pub fn new(model: ModelRef, corpus_fingerprint: impl Into<String>) -> Self {
        Self {
            embedding_space: model.embedding_space.clone(),
            dimensions: model.dimensions,
            model,
            corpus_fingerprint: corpus_fingerprint.into(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.model.validate()?;
        self.embedding_space.validate("corpus embedding-space ID")?;
        if self.corpus_fingerprint.trim().is_empty() {
            return Err(RetrievalError::InvalidDomain(
                "corpus embedding fingerprint must not be empty".into(),
            ));
        }
        if self.dimensions == 0 || self.dimensions != self.model.dimensions {
            return Err(RetrievalError::InvalidDomain(
                "corpus dimensions must equal the declared model dimensions".into(),
            ));
        }
        if self.embedding_space != self.model.embedding_space {
            return Err(RetrievalError::InvalidDomain(
                "corpus embedding space differs from its model declaration".into(),
            ));
        }
        Ok(())
    }
}

pub fn validate_model_compatibility(
    query_model: &ModelRef,
    corpus: &CorpusEmbeddingRef,
) -> Result<()> {
    query_model.validate()?;
    corpus.validate()?;
    if query_model.dimensions != corpus.dimensions {
        return Err(RetrievalError::InvalidDomain(format!(
            "query model has {} dimensions but corpus has {}",
            query_model.dimensions, corpus.dimensions
        )));
    }
    if query_model.modality != corpus.model.modality {
        return Err(RetrievalError::InvalidDomain(
            "query model and corpus modalities differ".into(),
        ));
    }
    if query_model.embedding_space != corpus.embedding_space {
        return Err(RetrievalError::InvalidDomain(
            "query model and corpus embedding spaces differ; equal dimensions do not imply compatibility"
                .into(),
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedDataset {
    pub schema_version: u32,
    pub id: DatasetId,
    pub version: u64,
    pub schema_fingerprint: Option<String>,
    pub format_version: Option<String>,
    pub corpora: BTreeMap<String, CorpusEmbeddingRef>,
}

impl ResolvedDataset {
    pub fn new(id: DatasetId, version: u64) -> Self {
        Self {
            schema_version: RESOLVED_DATASET_SCHEMA_VERSION,
            id,
            version,
            schema_fingerprint: None,
            format_version: None,
            corpora: BTreeMap::new(),
        }
    }

    pub fn with_corpus(
        mut self,
        vector_field: impl Into<String>,
        corpus: CorpusEmbeddingRef,
    ) -> Self {
        self.corpora.insert(vector_field.into(), corpus);
        self
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != RESOLVED_DATASET_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "resolved dataset",
                expected: RESOLVED_DATASET_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        self.id.validate("resolved dataset ID")?;
        for (field, corpus) in &self.corpora {
            if field.trim().is_empty() {
                return Err(RetrievalError::InvalidDomain(
                    "corpus vector field must not be empty".into(),
                ));
            }
            corpus.validate()?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    RawVector,
    TextToVector,
    SimilarToRow,
    FullText,
    Hybrid,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchInput {
    Vector(Vec<f64>),
    Text(String),
    SimilarToRow(RecordId),
    Hybrid {
        text: String,
        vector: Option<Vec<f64>>,
    },
}

impl SearchInput {
    pub fn fingerprint(&self) -> Result<String> {
        sha256_json(self)
    }

    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Vector(vector) => validate_finite_vector(vector, "search input"),
            Self::Text(text) => validate_nonempty(text, "search text"),
            Self::SimilarToRow(record_id) => record_id.validate("similar row ID"),
            Self::Hybrid { text, vector } => {
                validate_nonempty(text, "hybrid search text")?;
                if let Some(vector) = vector {
                    validate_finite_vector(vector, "hybrid vector")?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterStage {
    PreFilter,
    PostFilter,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilterSpec {
    pub expression: String,
    pub stage: FilterStage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FusionConfig {
    ReciprocalRankFusion { rank_constant: u32 },
}

impl FusionConfig {
    pub fn validate(&self) -> Result<()> {
        match *self {
            Self::ReciprocalRankFusion { rank_constant: 0 } => Err(RetrievalError::InvalidDomain(
                "RRF rank constant must be greater than zero".into(),
            )),
            Self::ReciprocalRankFusion { .. } => Ok(()),
        }
    }
}

/// Strategy used to combine vector and full-text scores in hybrid search.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HybridFusionStrategy {
    Rrf,
    Linear,
}

/// Optional cross-encoder reranker metadata for lane display and Python/TypeScript codegen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RerankerMetadata {
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_n: Option<usize>,
}

impl RerankerMetadata {
    pub fn validate(&self) -> Result<()> {
        validate_nonempty(&self.provider, "reranker metadata provider")?;
        validate_nonempty(&self.model, "reranker metadata model")?;
        if let Some(endpoint) = &self.endpoint {
            validate_nonempty(endpoint, "reranker metadata endpoint")?;
        }
        if self.top_n == Some(0) {
            return Err(RetrievalError::InvalidDomain(
                "reranker top_n must be greater than zero".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RerankerConfig {
    pub provider: String,
    pub model_id: String,
    pub revision: String,
    pub parameters: BTreeMap<String, String>,
}

impl RerankerConfig {
    pub fn validate(&self) -> Result<()> {
        for (field, value) in [
            ("reranker provider", &self.provider),
            ("reranker model ID", &self.model_id),
            ("reranker revision", &self.revision),
        ] {
            validate_nonempty(value, field)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchIntent {
    pub schema_version: u32,
    pub dataset: DatasetRef,
    pub mode: SearchMode,
    pub input: SearchInput,
    pub model: Option<ModelRef>,
    pub vector_field: Option<String>,
    pub metric: Option<VectorMetric>,
    pub top_k: usize,
    pub filters: Vec<FilterSpec>,
    pub execution: ExecutionMode,
    pub index_params: BTreeMap<String, Value>,
    pub fts_fields: Vec<String>,
    pub fusion: Option<FusionConfig>,
    pub reranker: Option<RerankerConfig>,
    /// Optional hybrid fusion strategy (`rrf` or `linear`). When `None`,
    /// falls back to `fusion` (`ReciprocalRankFusion`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fusion_strategy: Option<HybridFusionStrategy>,
    /// Optional vector weight in `0.0..=1.0` for linear hybrid fusion
    /// (FTS weight is `1.0 - linear_weight`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linear_weight: Option<f32>,
    /// Optional cross-encoder reranker metadata for export and lane annotations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reranker_metadata: Option<RerankerMetadata>,
    /// Similar-to-row only: drop the source row from its own results.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exclude_source_row: bool,
}

pub type SearchConfig = SearchIntent;

impl SearchIntent {
    pub fn new(dataset: DatasetRef, mode: SearchMode, input: SearchInput, top_k: usize) -> Self {
        Self {
            schema_version: SEARCH_INTENT_SCHEMA_VERSION,
            dataset,
            mode,
            input,
            model: None,
            vector_field: None,
            metric: None,
            top_k,
            filters: Vec::new(),
            execution: ExecutionMode::Exact,
            index_params: BTreeMap::new(),
            fts_fields: Vec::new(),
            fusion: None,
            reranker: None,
            fusion_strategy: None,
            linear_weight: None,
            reranker_metadata: None,
            exclude_source_row: false,
        }
    }

    /// Configure linear hybrid score fusion with `vector_weight` in `0.0..=1.0`.
    pub fn with_linear_fusion(mut self, vector_weight: f32) -> Self {
        self.fusion_strategy = Some(HybridFusionStrategy::Linear);
        self.linear_weight = Some(vector_weight);
        self
    }

    /// Attach optional cross-encoder reranker metadata for lane display and codegen.
    pub fn with_reranker_metadata(mut self, metadata: RerankerMetadata) -> Self {
        self.reranker_metadata = Some(metadata);
        self
    }

    /// Effective hybrid fusion strategy (defaults to RRF when unspecified).
    pub fn effective_fusion_strategy(&self) -> HybridFusionStrategy {
        self.fusion_strategy.unwrap_or(HybridFusionStrategy::Rrf)
    }

    /// Effective vector weight for linear fusion (defaults to `0.5` when unspecified).
    pub fn effective_linear_weight(&self) -> f32 {
        self.linear_weight.unwrap_or(0.5)
    }

    pub fn raw_vector(
        dataset: DatasetRef,
        model: ModelRef,
        vector_field: impl Into<String>,
        metric: VectorMetric,
        vector: Vec<f64>,
        top_k: usize,
    ) -> Self {
        let mut intent = Self::new(
            dataset,
            SearchMode::RawVector,
            SearchInput::Vector(vector),
            top_k,
        );
        intent.model = Some(model);
        intent.vector_field = Some(vector_field.into());
        intent.metric = Some(metric);
        intent
    }

    /// Embed `text` with the configured query model, then search `vector_field`.
    pub fn text_to_vector(
        dataset: DatasetRef,
        model: ModelRef,
        vector_field: impl Into<String>,
        metric: VectorMetric,
        text: impl Into<String>,
        top_k: usize,
    ) -> Self {
        let mut intent = Self::new(
            dataset,
            SearchMode::TextToVector,
            SearchInput::Text(text.into()),
            top_k,
        );
        intent.model = Some(model);
        intent.vector_field = Some(vector_field.into());
        intent.metric = Some(metric);
        intent
    }

    /// Search with the stored vector of the row whose stable ID is `record_id`.
    pub fn similar_to_row(
        dataset: DatasetRef,
        model: ModelRef,
        vector_field: impl Into<String>,
        metric: VectorMetric,
        record_id: RecordId,
        top_k: usize,
    ) -> Self {
        let mut intent = Self::new(
            dataset,
            SearchMode::SimilarToRow,
            SearchInput::SimilarToRow(record_id),
            top_k,
        );
        intent.model = Some(model);
        intent.vector_field = Some(vector_field.into());
        intent.metric = Some(metric);
        intent
    }

    pub fn full_text(dataset: DatasetRef, text: impl Into<String>, top_k: usize) -> Self {
        Self::new(
            dataset,
            SearchMode::FullText,
            SearchInput::Text(text.into()),
            top_k,
        )
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != SEARCH_INTENT_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "search intent",
                expected: SEARCH_INTENT_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        self.dataset.validate()?;
        self.input.validate()?;
        if self.top_k == 0 {
            return Err(RetrievalError::ZeroK);
        }
        if let Some(model) = &self.model {
            model.validate()?;
        }
        for filter in &self.filters {
            validate_nonempty(&filter.expression, "filter expression")?;
        }
        if self.exclude_source_row && self.mode != SearchMode::SimilarToRow {
            return Err(RetrievalError::InvalidDomain(
                "excluding the source row applies only to similar-to-row search".into(),
            ));
        }
        if self.fts_fields.iter().any(|field| field.trim().is_empty()) {
            return Err(RetrievalError::InvalidDomain(
                "FTS field names must not be empty".into(),
            ));
        }
        if let Some(fusion) = &self.fusion {
            fusion.validate()?;
        }
        if let Some(weight) = self.linear_weight
            && (!weight.is_finite() || !(0.0..=1.0).contains(&weight))
        {
            return Err(RetrievalError::InvalidDomain(
                "linear fusion weight must be a finite value in 0.0..=1.0".into(),
            ));
        }
        if let Some(reranker) = &self.reranker {
            reranker.validate()?;
        }
        if let Some(metadata) = &self.reranker_metadata {
            metadata.validate()?;
        }

        match self.mode {
            SearchMode::RawVector => {
                self.require_vector_parts()?;
                let SearchInput::Vector(vector) = &self.input else {
                    return Err(mode_input_mismatch("raw vector"));
                };
                self.validate_query_dimensions(vector)?;
            }
            SearchMode::TextToVector => {
                self.require_vector_parts()?;
                if !matches!(self.input, SearchInput::Text(_)) {
                    return Err(mode_input_mismatch("text-to-vector"));
                }
            }
            SearchMode::SimilarToRow => {
                self.require_vector_parts()?;
                if !matches!(self.input, SearchInput::SimilarToRow(_)) {
                    return Err(mode_input_mismatch("similar-to-row"));
                }
            }
            SearchMode::FullText => {
                if !matches!(self.input, SearchInput::Text(_)) {
                    return Err(mode_input_mismatch("full-text"));
                }
                if self.model.is_some() || self.vector_field.is_some() || self.metric.is_some() {
                    return Err(RetrievalError::InvalidDomain(
                        "full-text search cannot declare vector model, field, or metric".into(),
                    ));
                }
            }
            SearchMode::Hybrid => {
                self.require_vector_parts()?;
                let SearchInput::Hybrid { vector, .. } = &self.input else {
                    return Err(mode_input_mismatch("hybrid"));
                };
                if let Some(vector) = vector {
                    self.validate_query_dimensions(vector)?;
                }
                if self.fusion.is_none()
                    && self.fusion_strategy != Some(HybridFusionStrategy::Linear)
                {
                    return Err(RetrievalError::InvalidDomain(
                        "hybrid search requires an explicit fusion configuration".into(),
                    ));
                }
                if self.fts_fields.is_empty() {
                    return Err(RetrievalError::InvalidDomain(
                        "hybrid search requires at least one FTS field".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn validate_resolved(&self, dataset: &ResolvedDataset) -> Result<()> {
        self.validate()?;
        dataset.validate()?;
        if self.dataset.id != dataset.id {
            return Err(RetrievalError::InvalidDomain(
                "resolved dataset ID differs from the frozen intent".into(),
            ));
        }
        if self.mode != SearchMode::FullText {
            let model = self.model.as_ref().expect("validated vector model");
            let vector_field = self.vector_field.as_ref().expect("validated vector field");
            let corpus = dataset.corpora.get(vector_field).ok_or_else(|| {
                RetrievalError::InvalidDomain(format!(
                    "resolved dataset has no declared corpus for vector field `{vector_field}`"
                ))
            })?;
            validate_model_compatibility(model, corpus)?;
        }
        Ok(())
    }

    fn require_vector_parts(&self) -> Result<()> {
        if self.model.is_none() || self.vector_field.is_none() || self.metric.is_none() {
            return Err(RetrievalError::InvalidDomain(
                "vector search requires model, vector field, and metric".into(),
            ));
        }
        validate_nonempty(
            self.vector_field.as_ref().expect("checked vector field"),
            "vector field",
        )
    }

    fn validate_query_dimensions(&self, vector: &[f64]) -> Result<()> {
        let dimensions = self.model.as_ref().expect("checked model").dimensions;
        if vector.len() != dimensions {
            return Err(RetrievalError::InvalidDomain(format!(
                "query vector has {} dimensions but model declares {dimensions}",
                vector.len()
            )));
        }
        Ok(())
    }
}

fn validate_nonempty(value: &str, field: &'static str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(RetrievalError::InvalidDomain(format!(
            "{field} must not be empty"
        )));
    }
    Ok(())
}

fn validate_finite_vector(vector: &[f64], field: &'static str) -> Result<()> {
    if vector.is_empty() {
        return Err(RetrievalError::InvalidDomain(format!(
            "{field} vector must not be empty"
        )));
    }
    if let Some(index) = vector.iter().position(|value| !value.is_finite()) {
        return Err(RetrievalError::InvalidDomain(format!(
            "{field} vector contains a non-finite value at index {index}"
        )));
    }
    Ok(())
}

fn mode_input_mismatch(mode: &'static str) -> RetrievalError {
    RetrievalError::InvalidDomain(format!("{mode} mode and search input type differ"))
}
