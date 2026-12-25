//! Pure state of the search playground (spec 6.7): query modes beyond the
//! raw vector, index-aware full-text fields, metric compatibility with the
//! chosen column's vector index, filters with documented pre/post semantics,
//! RRF settings, and the mapping to and from named saved searches. No window
//! is needed, so every rule is unit tested.

use sqlly_ai::rerank::{
    DEFAULT_RERANK_TIMEOUT_SECS, RerankConfig as AiRerankConfig,
    RerankerProvider as AiRerankerProvider,
};
use sqlly_lance::search_modes::{
    FullTextSearchRequest, FusionStrategy, HybridSearchRequest, ReciprocalRankFusion,
};
use sqlly_lance::{DistanceMetric, IndexList, IndexMetadata, SearchMode, SearchRequest};
use sqlly_services::retrieval_lab::saved_search::{
    SavedFilterStage, SavedSearch, SavedSearchConfig, SavedSearchInputs, SavedSearchMode,
};

pub use sqlly_lance::search_modes::DEFAULT_RRF_RANK_CONSTANT;
pub type PlaygroundMode = SavedSearchMode;
pub type FilterStage = SavedFilterStage;

pub const DEFAULT_LINEAR_VECTOR_WEIGHT: f32 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaygroundFusionStrategy {
    #[default]
    Rrf,
    Linear,
}

pub const PLAYGROUND_FUSION_STRATEGIES: [PlaygroundFusionStrategy; 2] = [
    PlaygroundFusionStrategy::Rrf,
    PlaygroundFusionStrategy::Linear,
];

impl PlaygroundFusionStrategy {
    pub fn label_key(self) -> &'static str {
        match self {
            Self::Rrf => "lance.search.hybrid.fusion_rrf",
            Self::Linear => "lance.search.hybrid.fusion_linear",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaygroundRerankerProvider {
    #[default]
    None,
    Cohere,
    Jina,
    BgeLocal,
    CrossEncoderCompatible,
}

pub const PLAYGROUND_RERANKER_PROVIDERS: [PlaygroundRerankerProvider; 5] = [
    PlaygroundRerankerProvider::None,
    PlaygroundRerankerProvider::Cohere,
    PlaygroundRerankerProvider::Jina,
    PlaygroundRerankerProvider::BgeLocal,
    PlaygroundRerankerProvider::CrossEncoderCompatible,
];

impl PlaygroundRerankerProvider {
    pub fn ai_provider(self) -> Option<AiRerankerProvider> {
        match self {
            Self::None => None,
            Self::Cohere => Some(AiRerankerProvider::Cohere),
            Self::Jina => Some(AiRerankerProvider::Jina),
            Self::BgeLocal => Some(AiRerankerProvider::BgeLocal),
            Self::CrossEncoderCompatible => Some(AiRerankerProvider::CrossEncoderCompatible),
        }
    }

    pub fn default_model(self) -> &'static str {
        self.ai_provider()
            .map_or("", AiRerankerProvider::default_model)
    }

    pub fn default_endpoint(self) -> &'static str {
        self.ai_provider()
            .map_or("", AiRerankerProvider::default_endpoint)
    }

    pub fn env_api_key_name(self) -> Option<&'static str> {
        match self {
            Self::Cohere => Some("COHERE_API_KEY"),
            Self::Jina => Some("JINA_API_KEY"),
            Self::None | Self::BgeLocal | Self::CrossEncoderCompatible => None,
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::None => "lance.search.hybrid.reranker_none",
            Self::Cohere => "lance.search.hybrid.reranker_cohere",
            Self::Jina => "lance.search.hybrid.reranker_jina",
            Self::BgeLocal => "lance.search.hybrid.reranker_bge",
            Self::CrossEncoderCompatible => "lance.search.hybrid.reranker_cross_encoder",
        }
    }
}

pub const PLAYGROUND_MODES: [PlaygroundMode; 4] = [
    PlaygroundMode::Vector,
    PlaygroundMode::FilteredVector,
    PlaygroundMode::FullText,
    PlaygroundMode::Hybrid,
];
pub const FILTER_STAGES: [FilterStage; 2] = [FilterStage::PreFilter, FilterStage::PostFilter];
pub const ALL_METRICS: [DistanceMetric; 3] = [
    DistanceMetric::L2,
    DistanceMetric::Cosine,
    DistanceMetric::Dot,
];
pub const MAX_TEXT_QUERY_CHARS: usize = 4_096;
pub const MAX_FILTER_CHARS: usize = 4_096;
pub const MAX_RRF_RANK_CONSTANT: u32 = 10_000;

/// The version a result summary names: only one the tab's breadcrumb does
/// not already show (a pinned saved search, a checkout moved since).
pub fn summary_version(result_version: u64, tab_version: Option<u64>) -> Option<u64> {
    (tab_version != Some(result_version)).then_some(result_version)
}

/// The top hit a search verdict names: its ID and the score it ranked by.
#[derive(Debug, Clone, PartialEq)]
pub struct BestMatch {
    pub id: String,
    pub score_column: String,
    pub score: f64,
}

/// The score a search ranked by, in the order a result carries them.
const PRIMARY_SCORES: [&str; 4] = ["_rerank_score", "_relevance_score", "_distance", "_score"];

/// The first row's ID (from `id_column`) and its primary score, or `None`
/// when there are no rows, no such ID column or no numeric score.
pub fn best_match(
    columns: &[sqlly_core::ResultColumn],
    rows: &[Vec<sqlly_core::CellValue>],
    id_column: &str,
) -> Option<BestMatch> {
    use sqlly_core::CellValue;
    let first = rows.first()?;
    let position = |name: &str| columns.iter().position(|column| column.name == name);
    let id = match first.get(position(id_column)?)? {
        CellValue::String(text) => text.clone(),
        CellValue::I64(value) => value.to_string(),
        CellValue::F64(value) => value.to_string(),
        _ => return None,
    };
    PRIMARY_SCORES.iter().find_map(|name| {
        let score = match first.get(position(name)?)? {
            CellValue::F64(value) => *value,
            CellValue::I64(value) => *value as f64,
            _ => return None,
        };
        Some(BestMatch {
            id: id.clone(),
            score_column: (*name).to_string(),
            score,
        })
    })
}

/// The Search tab's verdict: "10 results in 19 ms · best match chunk-00043
/// (distance 0.1200)", naming the dataset version only when the tab's
/// breadcrumb does not already show it (see [`summary_version`]).
pub fn search_verdict_text(
    count: usize,
    elapsed_ms: u128,
    result_version: u64,
    tab_version: Option<u64>,
    best: Option<&BestMatch>,
) -> String {
    let elapsed = crate::lance::view_support::ms_text(elapsed_ms as f64);
    if count == 0 {
        return crate::localization::format(
            "lance.search.verdict_no_results",
            &[("elapsed_ms", elapsed.as_str())],
        );
    }
    let count = crate::localization::count(count);
    let mut parts = vec![match summary_version(result_version, tab_version) {
        Some(version) => crate::localization::format(
            "lance.search.playground.result_summary",
            &[
                ("count", count.as_str()),
                ("elapsed_ms", &elapsed),
                ("version", &version.to_string()),
            ],
        ),
        None => crate::localization::format(
            "lance.search.result_count_summary",
            &[("count", count.as_str()), ("elapsed_ms", &elapsed)],
        ),
    }];
    if let Some(best) = best {
        let key = match best.score_column.as_str() {
            "_distance" => "lance.search.verdict_best_distance",
            "_relevance_score" | "_rerank_score" => "lance.search.verdict_best_relevance",
            _ => "lance.search.verdict_best_score",
        };
        parts.push(crate::localization::format(
            key,
            &[
                ("id", best.id.as_str()),
                (
                    "score",
                    &crate::lance::view_support::format_score(best.score),
                ),
            ],
        ));
    }
    parts.join(" · ")
}

pub fn mode_label_key(mode: PlaygroundMode) -> &'static str {
    match mode {
        PlaygroundMode::Vector => "lance.search.playground.mode_vector",
        PlaygroundMode::FilteredVector => "lance.search.playground.mode_filtered_vector",
        PlaygroundMode::FullText => "lance.search.playground.mode_full_text",
        PlaygroundMode::Hybrid => "lance.search.playground.mode_hybrid",
    }
}

pub fn stage_label_key(stage: FilterStage) -> &'static str {
    match stage {
        FilterStage::PreFilter => "lance.search.playground.stage_prefilter",
        FilterStage::PostFilter => "lance.search.playground.stage_postfilter",
    }
}

/// What the chosen filter stage means, shown under the filter input.
pub fn stage_semantics_key(stage: FilterStage) -> &'static str {
    match stage {
        FilterStage::PreFilter => "lance.search.playground.prefilter_semantics",
        FilterStage::PostFilter => "lance.search.playground.postfilter_semantics",
    }
}

pub fn metric_label(metric: DistanceMetric) -> &'static str {
    match metric {
        DistanceMetric::L2 => "L2",
        DistanceMetric::Cosine => "Cosine",
        DistanceMetric::Dot => "Dot",
        DistanceMetric::Hamming => "Hamming",
    }
}

/// The same recognition rule `sqlly-lance` applies before a full-text search.
pub fn is_full_text_index(index: &IndexMetadata) -> bool {
    index.index_type.eq_ignore_ascii_case("fts")
        || index.index_type.eq_ignore_ascii_case("inverted")
        || index
            .type_url
            .as_deref()
            .is_some_and(|type_url| type_url.ends_with("InvertedIndexDetails"))
}

pub fn is_vector_index(index: &IndexMetadata) -> bool {
    if index
        .type_url
        .as_deref()
        .is_some_and(|type_url| type_url.ends_with("VectorIndexDetails"))
    {
        return true;
    }
    let kind = index.index_type.to_ascii_uppercase();
    kind.starts_with("IVF") || kind.starts_with("HNSW")
}

/// Columns that have a single-column full-text index, in index order.
pub fn full_text_columns(indexes: Option<&IndexList>) -> Vec<String> {
    let mut columns = Vec::new();
    for index in indexes.map(|list| list.indices.as_slice()).unwrap_or(&[]) {
        if index.columns.len() == 1 && is_full_text_index(index) {
            let column = index.columns[0].clone();
            if !columns.contains(&column) {
                columns.push(column);
            }
        }
    }
    columns
}

/// The metric a vector index reports in its details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexMetric {
    Known(DistanceMetric),
    /// A metric the search form cannot run (for example Hamming).
    Other(String),
    /// The index details do not name a metric (older indices report `{}`).
    Unreported,
}

pub fn vector_index_metric(index: &IndexMetadata) -> IndexMetric {
    let Some(value) = index
        .details
        .as_ref()
        .and_then(|details| details.get("metric_type").or_else(|| details.get("metric")))
        .and_then(serde_json::Value::as_str)
    else {
        return IndexMetric::Unreported;
    };
    match value.to_ascii_uppercase().as_str() {
        "L2" | "EUCLIDEAN" => IndexMetric::Known(DistanceMetric::L2),
        "COSINE" => IndexMetric::Known(DistanceMetric::Cosine),
        "DOT" => IndexMetric::Known(DistanceMetric::Dot),
        "UNKNOWN" | "" => IndexMetric::Unreported,
        other => IndexMetric::Other(other.to_owned()),
    }
}

/// Why the metric select offers what it offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetricNote {
    /// Full-text search ranks by BM25; no vector metric applies.
    NotUsed,
    /// Exact search compares every row, so every metric is valid.
    ExactAll,
    /// The index list has not loaded (or failed); nothing is hidden.
    IndexesUnknown,
    /// No vector index covers the column; the search runs as a flat scan.
    NoVectorIndex,
    /// The index was built for these metrics; the rest are hidden.
    IndexMetric {
        index: String,
        metrics: Vec<DistanceMetric>,
    },
    /// The index does not report a usable metric; nothing is hidden.
    IndexMetricUnreported { index: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetricChoice {
    pub allowed: Vec<DistanceMetric>,
    pub hidden: Vec<DistanceMetric>,
    pub note: MetricNote,
}

impl MetricChoice {
    /// `current` when it is allowed, else the first allowed metric.
    pub fn resolve(&self, current: DistanceMetric) -> Option<DistanceMetric> {
        if self.allowed.contains(&current) {
            Some(current)
        } else {
            self.allowed.first().copied()
        }
    }
}

/// The metrics the playground offers for this column, mode and execution.
/// Exact search accepts every metric; approximate search only the metric
/// the column's vector index was built with, when the index reports it.
pub fn compatible_metrics(
    indexes: Option<&IndexList>,
    column: Option<&str>,
    execution: SearchMode,
    mode: PlaygroundMode,
) -> MetricChoice {
    let all = |note| MetricChoice {
        allowed: ALL_METRICS.to_vec(),
        hidden: Vec::new(),
        note,
    };
    if mode == PlaygroundMode::FullText {
        return MetricChoice {
            allowed: Vec::new(),
            hidden: Vec::new(),
            note: MetricNote::NotUsed,
        };
    }
    if execution == SearchMode::Exact {
        return all(MetricNote::ExactAll);
    }
    let Some(list) = indexes else {
        return all(MetricNote::IndexesUnknown);
    };
    let Some(column) = column else {
        return all(MetricNote::NoVectorIndex);
    };
    let covering: Vec<&IndexMetadata> = list
        .indices
        .iter()
        .filter(|index| index.columns.len() == 1 && index.columns[0] == column)
        .filter(|index| is_vector_index(index))
        .collect();
    let Some(first) = covering.first() else {
        return all(MetricNote::NoVectorIndex);
    };
    let mut known = Vec::new();
    for index in &covering {
        match vector_index_metric(index) {
            IndexMetric::Known(metric) => {
                if !known.contains(&metric) {
                    known.push(metric);
                }
            }
            IndexMetric::Other(_) | IndexMetric::Unreported => {
                return all(MetricNote::IndexMetricUnreported {
                    index: index.name.clone(),
                });
            }
        }
    }
    let allowed: Vec<DistanceMetric> = ALL_METRICS
        .iter()
        .copied()
        .filter(|metric| known.contains(metric))
        .collect();
    let hidden = ALL_METRICS
        .iter()
        .copied()
        .filter(|metric| !known.contains(metric))
        .collect();
    MetricChoice {
        allowed: allowed.clone(),
        hidden,
        note: MetricNote::IndexMetric {
            index: first.name.clone(),
            metrics: allowed,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaygroundError {
    /// The table has no full-text index, so full-text and hybrid are off.
    NoFullTextIndex,
    NoTextColumn,
    TextQuery,
    FilterRequired,
    Filter,
    RankConstant,
    LinearWeight,
    RerankerEndpoint,
    RerankerModel,
    RerankerApiKey,
}

impl PlaygroundError {
    pub fn message_key(self) -> &'static str {
        match self {
            Self::NoFullTextIndex => "lance.search.playground.error_no_fts_index",
            Self::NoTextColumn => "lance.search.playground.error_no_text_column",
            Self::TextQuery => "lance.search.playground.error_text_query",
            Self::FilterRequired => "lance.search.playground.error_filter_required",
            Self::Filter => "lance.search.playground.error_filter",
            Self::RankConstant => "lance.search.playground.error_rank_constant",
            Self::LinearWeight => "lance.search.playground.error_linear_weight",
            Self::RerankerEndpoint => "lance.search.playground.error_reranker_endpoint",
            Self::RerankerModel => "lance.search.playground.error_reranker_model",
            Self::RerankerApiKey => "lance.search.playground.error_reranker_api_key",
        }
    }
}

/// The playground inputs as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaygroundDraft {
    pub mode: PlaygroundMode,
    pub text_query: String,
    pub text_column: Option<String>,
    pub filter: String,
    pub stage: FilterStage,
    pub fusion_strategy: PlaygroundFusionStrategy,
    pub rank_constant: String,
    pub vector_weight: String,
    pub reranker_provider: PlaygroundRerankerProvider,
    pub reranker_model: String,
    pub reranker_endpoint: String,
    /// Session-only reranker API key; never persisted in saved search JSON.
    pub reranker_api_key: String,
}

impl Default for PlaygroundDraft {
    fn default() -> Self {
        Self {
            mode: PlaygroundMode::Vector,
            text_query: String::new(),
            text_column: None,
            filter: String::new(),
            stage: FilterStage::PreFilter,
            fusion_strategy: PlaygroundFusionStrategy::Rrf,
            rank_constant: DEFAULT_RRF_RANK_CONSTANT.to_string(),
            vector_weight: format!("{DEFAULT_LINEAR_VECTOR_WEIGHT:.1}"),
            reranker_provider: PlaygroundRerankerProvider::None,
            reranker_model: String::new(),
            reranker_endpoint: String::new(),
            reranker_api_key: String::new(),
        }
    }
}

impl PlaygroundDraft {
    /// Keeps the chosen text column only while it still has an FTS index.
    pub fn set_full_text_columns(&mut self, columns: &[String]) {
        if self
            .text_column
            .as_ref()
            .is_some_and(|column| columns.contains(column))
        {
            return;
        }
        self.text_column = columns.first().cloned();
    }

    /// The filter and pre-filter flag a vector, full-text or hybrid request
    /// carries. Plain vector mode never filters; filtered vector requires one.
    pub fn filter(&self) -> Result<Option<(String, bool)>, PlaygroundError> {
        if !self.mode.uses_filter() {
            return Ok(None);
        }
        let filter = self.filter.trim();
        if filter.is_empty() {
            return if self.mode == PlaygroundMode::FilteredVector {
                Err(PlaygroundError::FilterRequired)
            } else {
                Ok(None)
            };
        }
        if filter.chars().count() > MAX_FILTER_CHARS
            || filter
                .chars()
                .any(|ch| ch.is_control() && !ch.is_whitespace())
        {
            return Err(PlaygroundError::Filter);
        }
        Ok(Some((
            filter.to_owned(),
            self.stage == FilterStage::PreFilter,
        )))
    }

    pub fn rank_constant(&self) -> Result<u32, PlaygroundError> {
        self.rank_constant
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|value| (1..=MAX_RRF_RANK_CONSTANT).contains(value))
            .ok_or(PlaygroundError::RankConstant)
    }

    pub fn linear_vector_weight(&self) -> Result<f32, PlaygroundError> {
        self.vector_weight
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|value| value.is_finite() && (0.0..=1.0).contains(value))
            .ok_or(PlaygroundError::LinearWeight)
    }

    /// Vector vs full-text percentage split for display when linear weight is valid.
    pub fn weight_split_percentages(&self) -> Option<(u32, u32)> {
        let weight = self.linear_vector_weight().ok()?;
        let vector_pct = (weight * 100.0).round() as u32;
        Some((vector_pct, 100u32.saturating_sub(vector_pct)))
    }

    pub fn fusion(&self) -> Result<FusionStrategy, PlaygroundError> {
        match self.fusion_strategy {
            PlaygroundFusionStrategy::Rrf => Ok(FusionStrategy::Rrf {
                k: self.rank_constant()? as f32,
            }),
            PlaygroundFusionStrategy::Linear => Ok(FusionStrategy::Linear {
                vector_weight: self.linear_vector_weight()?,
            }),
        }
    }

    /// Builds an `sqlly_ai::rerank::RerankConfig` when a reranker provider is
    /// selected. Falls back to the provider's standard environment variable
    /// (`COHERE_API_KEY` / `JINA_API_KEY`) when the masked input is blank.
    pub fn rerank_config(&self) -> Result<Option<AiRerankConfig>, PlaygroundError> {
        let Some(provider) = self.reranker_provider.ai_provider() else {
            return Ok(None);
        };
        let endpoint = {
            let trimmed = self.reranker_endpoint.trim();
            if trimmed.is_empty() {
                provider.default_endpoint().to_owned()
            } else {
                trimmed.to_owned()
            }
        };
        if !endpoint.starts_with("http://") && !endpoint.starts_with("https://") {
            return Err(PlaygroundError::RerankerEndpoint);
        }
        let model = {
            let trimmed = self.reranker_model.trim();
            if trimmed.is_empty() {
                provider.default_model().to_owned()
            } else {
                trimmed.to_owned()
            }
        };
        if model.is_empty() {
            return Err(PlaygroundError::RerankerModel);
        }
        let api_key = {
            let trimmed = self.reranker_api_key.trim();
            if !trimmed.is_empty() {
                Some(trimmed.to_owned())
            } else {
                self.reranker_provider
                    .env_api_key_name()
                    .and_then(|var| std::env::var(var).ok())
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            }
        };
        if provider.requires_api_key() && api_key.is_none() {
            return Err(PlaygroundError::RerankerApiKey);
        }
        Ok(Some(AiRerankConfig {
            provider,
            endpoint,
            model,
            api_key,
            timeout_secs: DEFAULT_RERANK_TIMEOUT_SECS,
        }))
    }

    fn text(&self, full_text_columns: &[String]) -> Result<(String, String), PlaygroundError> {
        if full_text_columns.is_empty() {
            return Err(PlaygroundError::NoFullTextIndex);
        }
        let column = self
            .text_column
            .clone()
            .filter(|column| full_text_columns.contains(column))
            .ok_or(PlaygroundError::NoTextColumn)?;
        let text = self.text_query.trim();
        if text.is_empty()
            || text.chars().count() > MAX_TEXT_QUERY_CHARS
            || text
                .chars()
                .any(|ch| ch.is_control() && !ch.is_whitespace())
        {
            return Err(PlaygroundError::TextQuery);
        }
        Ok((column, text.to_owned()))
    }

    pub fn full_text_request(
        &self,
        table: &str,
        version: Option<u64>,
        k: usize,
        full_text_columns: &[String],
    ) -> Result<FullTextSearchRequest, PlaygroundError> {
        let (column, text) = self.text(full_text_columns)?;
        let mut request = FullTextSearchRequest::new(table, column, text);
        request.version = version;
        request.k = k;
        if let Some((filter, prefilter)) = self.filter()? {
            request.filter = Some(filter);
            request.prefilter = prefilter;
        }
        Ok(request)
    }

    /// A hybrid request around an already validated vector request (which
    /// carries the filter, see [`Self::filter`]).
    pub fn hybrid_request(
        &self,
        vector: SearchRequest,
        full_text_columns: &[String],
    ) -> Result<HybridSearchRequest, PlaygroundError> {
        let (column, text) = self.text(full_text_columns)?;
        let fusion = self.fusion()?;
        let mut request = HybridSearchRequest::new(vector, column, text).with_fusion(fusion);
        if let FusionStrategy::Rrf { k } = fusion {
            request.rrf = ReciprocalRankFusion {
                rank_constant: (k.round() as u32).max(1),
            };
        }
        Ok(request)
    }
}

/// The search form state a saved search captures besides the playground
/// draft: the vector half lives in the table view's form.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorSnapshot {
    pub vector_column: Option<String>,
    pub vector_json: String,
    pub top_k: usize,
    pub metric: DistanceMetric,
    pub execution: SearchMode,
}

pub fn saved_config(draft: &PlaygroundDraft, vector: &VectorSnapshot) -> SavedSearchConfig {
    let mode = draft.mode;
    let filter = draft.filter().ok().flatten();
    SavedSearchConfig {
        mode,
        top_k: vector.top_k,
        vector_column: mode
            .uses_vector()
            .then(|| vector.vector_column.clone())
            .flatten(),
        metric: mode.uses_vector().then_some(vector.metric),
        execution: mode.uses_vector().then_some(vector.execution),
        text_column: mode
            .uses_text()
            .then(|| draft.text_column.clone())
            .flatten(),
        filter_stage: filter.as_ref().map(|_| draft.stage),
        filter: filter.map(|(filter, _)| filter),
        rrf_rank_constant: (mode == PlaygroundMode::Hybrid)
            .then(|| draft.rank_constant().ok())
            .flatten(),
    }
}

/// The query inputs of the current search. A vector that does not parse is
/// left out rather than stored as text.
pub fn saved_inputs(draft: &PlaygroundDraft, vector: &VectorSnapshot) -> SavedSearchInputs {
    let mode = draft.mode;
    SavedSearchInputs {
        vector: mode
            .uses_vector()
            .then(|| serde_json::from_str::<Vec<f32>>(vector.vector_json.trim()).ok())
            .flatten(),
        text: mode
            .uses_text()
            .then(|| draft.text_query.trim().to_owned())
            .filter(|text| !text.is_empty()),
    }
}

/// Which version a saved search reruns at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RerunVersion {
    Pinned,
    Current,
}

/// What loading a saved search puts back into the forms.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedSearch {
    pub draft: PlaygroundDraft,
    pub vector_column: Option<String>,
    /// `None` when the inputs were not stored; the user must supply them.
    pub vector_json: Option<String>,
    pub top_k: usize,
    pub metric: Option<DistanceMetric>,
    pub execution: Option<SearchMode>,
    /// The version to search; `None` means the tab's current version.
    pub version: Option<u64>,
    pub inputs_missing: bool,
}

pub fn load_saved(search: &SavedSearch, rerun: RerunVersion) -> LoadedSearch {
    let config = &search.config;
    let inputs = search.inputs.as_ref();
    let draft = PlaygroundDraft {
        mode: config.mode,
        text_query: inputs
            .and_then(|inputs| inputs.text.clone())
            .unwrap_or_default(),
        text_column: config.text_column.clone(),
        filter: config.filter.clone().unwrap_or_default(),
        stage: config.filter_stage.unwrap_or(FilterStage::PreFilter),
        rank_constant: config
            .rrf_rank_constant
            .unwrap_or(DEFAULT_RRF_RANK_CONSTANT)
            .to_string(),
        ..PlaygroundDraft::default()
    };
    let vector_json = inputs
        .and_then(|inputs| inputs.vector.as_ref())
        .map(|vector| serde_json::to_string(vector).unwrap_or_default());
    let inputs_missing = (config.mode.uses_vector() && vector_json.is_none())
        || (config.mode.uses_text() && draft.text_query.is_empty());
    LoadedSearch {
        draft,
        vector_column: config.vector_column.clone(),
        vector_json,
        top_k: config.top_k,
        metric: config.metric,
        execution: config.execution,
        version: match rerun {
            RerunVersion::Pinned => search.pinned_version,
            RerunVersion::Current => None,
        },
        inputs_missing,
    }
}

/// The advanced search settings behind the Options disclosure, each set
/// only when it differs from what a fresh search would use.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OptionOverrides {
    /// A vector column other than the first one.
    pub vector_column: Option<String>,
    /// Approximate (index) search instead of an exact scan.
    pub approximate: bool,
    /// A distance metric other than the first one the index allows.
    pub metric: Option<DistanceMetric>,
    /// A text field other than the first indexed one.
    pub text_column: Option<String>,
    /// An RRF k other than the default.
    pub rank_constant: Option<String>,
    /// Linear fusion vector weight when Linear strategy is selected.
    pub linear_weight: Option<String>,
    /// Reranker provider when post-fusion reranking is enabled.
    pub reranker: Option<PlaygroundRerankerProvider>,
    pub filter_set: bool,
    pub post_filter: bool,
}

impl OptionOverrides {
    /// What the mode actually uses of the draft and the vector form's
    /// choices; settings the mode ignores never count as changed.
    pub fn for_mode(
        mode: PlaygroundMode,
        vector_column: Option<String>,
        approximate: bool,
        metric: Option<DistanceMetric>,
        draft: &PlaygroundDraft,
        full_text_columns: &[String],
    ) -> Self {
        let vector = mode.uses_vector();
        let rank = draft.rank_constant.trim();
        let weight = draft.vector_weight.trim();
        Self {
            vector_column: vector.then_some(vector_column).flatten(),
            approximate: vector && approximate,
            metric: vector.then_some(metric).flatten(),
            text_column: mode
                .uses_text()
                .then(|| draft.text_column.clone())
                .flatten()
                .filter(|column| full_text_columns.first() != Some(column)),
            rank_constant: (mode == PlaygroundMode::Hybrid
                && draft.fusion_strategy == PlaygroundFusionStrategy::Rrf
                && !rank.is_empty()
                && rank != DEFAULT_RRF_RANK_CONSTANT.to_string())
            .then(|| rank.to_string()),
            linear_weight: (mode == PlaygroundMode::Hybrid
                && draft.fusion_strategy == PlaygroundFusionStrategy::Linear
                && !weight.is_empty())
            .then(|| weight.to_string()),
            reranker: (mode == PlaygroundMode::Hybrid
                && draft.reranker_provider != PlaygroundRerankerProvider::None)
                .then_some(draft.reranker_provider),
            // A filtered-vector search shows its required filter up front.
            filter_set: mode.uses_filter()
                && mode != PlaygroundMode::FilteredVector
                && !draft.filter.trim().is_empty(),
            post_filter: mode.uses_filter() && draft.stage == FilterStage::PostFilter,
        }
    }

    /// "column embedding · approximate · filter set", one entry per
    /// changed setting, for the collapsed Options line.
    pub fn summary(&self) -> Vec<String> {
        let mut parts = Vec::new();
        if let Some(column) = &self.vector_column {
            parts.push(crate::localization::format(
                "lance.search.options.summary_vector_column",
                &[("column", column)],
            ));
        }
        if self.approximate {
            parts.push(crate::localization::text(
                "lance.search.options.summary_approximate",
            ));
        }
        if let Some(metric) = self.metric {
            parts.push(crate::localization::format(
                "lance.search.options.summary_metric",
                &[("metric", metric_label(metric))],
            ));
        }
        if let Some(column) = &self.text_column {
            parts.push(crate::localization::format(
                "lance.search.options.summary_text_column",
                &[("column", column)],
            ));
        }
        if let Some(rank) = &self.rank_constant {
            parts.push(crate::localization::format(
                "lance.search.options.summary_rank_constant",
                &[("k", rank)],
            ));
        }
        if let Some(weight) = &self.linear_weight {
            parts.push(crate::localization::format(
                "lance.search.options.summary_linear_weight",
                &[("weight", weight)],
            ));
        }
        if let Some(provider) = self.reranker {
            let name = crate::localization::text(provider.label_key());
            parts.push(crate::localization::format(
                "lance.search.options.summary_reranker",
                &[("provider", name.as_str())],
            ));
        }
        if self.filter_set {
            parts.push(crate::localization::text(
                "lance.search.options.summary_filter_set",
            ));
        }
        if self.post_filter {
            parts.push(crate::localization::text(
                "lance.search.options.summary_post_filter",
            ));
        }
        parts
    }
}

#[cfg(test)]
#[path = "model_tests.rs"]
mod tests;
